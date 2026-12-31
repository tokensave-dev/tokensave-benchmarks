//! MCP servers under load: parallel clients, syncs during queries, a client
//! that reads late, and bursts of file changes with the watcher.
//!
//! Every answer is compared with the one that the same server version gave
//! without load. A wrong answer or a failed call is reported as a problem and
//! is never a timing sample.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::mem;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use clap::Args;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::corpus_bench::graph;
use crate::isolation::IsolatedEnv;
use crate::manifest::{file_sha256, BuildInfo, HardwareInfo};
use crate::plugin_hooks::{check_out, checked, isolated};
use crate::proc_tree::ProcUnits;
use crate::process;
use crate::shared_mcp::{Reply, SharedMcp};
use crate::stats::{median, shuffle, Summary};
use crate::stdio_mcp::{response_error, StdioMcp};

const SUITE: &str = include_str!("../benchmarks/mcp-load/suite.json");
const CALL_DEADLINE: Duration = Duration::from_secs(60);
const START_DEADLINE: Duration = Duration::from_secs(60);
/// A server with a running sync gives up waiting for it after 5 s.
const STOP_DEADLINE: Duration = Duration::from_secs(20);
const RESOURCE_INTERVAL: Duration = Duration::from_millis(100);
/// Pause between two looks at whether changed files are visible.
const VISIBLE_INTERVAL: Duration = Duration::from_millis(100);
/// The watcher is given this long. The on-demand check runs every 30 s.
const VISIBLE_DEADLINE: Duration = Duration::from_secs(90);
/// Requests that the slow client sends before it reads anything.
const UNREAD_REQUESTS: usize = 2_000;
const UNREAD_PAUSE: Duration = Duration::from_secs(5);
/// Clients that query while the project is synced.
const CLIENTS_DURING_SYNCS: usize = 4;
/// Runs of the control command before each measurement.
const CONTROL_COMMANDS: usize = 50;
/// Examples of each problem in the report.
const MAX_PROBLEMS: usize = 5;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Args)]
pub struct LoadArgs {
    #[arg(long = "external-bin")]
    binary: PathBuf,
    /// Local clone of the project.
    #[arg(long)]
    source: Option<PathBuf>,
    /// Numbers of clients at the same time.
    #[arg(long, value_delimiter = ',', default_value = "1,2,4,8,16")]
    clients: Vec<usize>,
    /// Calls for each number of clients in one round. The 99th percentile needs 100.
    #[arg(long, default_value_t = 400)]
    calls: usize,
    /// Rounds with all numbers of clients in random order.
    #[arg(long, default_value_t = 3)]
    rounds: usize,
    /// Times that a file is added, moved and deleted while clients send queries.
    #[arg(long, default_value_t = 10)]
    change_rounds: usize,
    /// Bursts of file changes of each kind.
    #[arg(long, default_value_t = 5)]
    bursts: usize,
    #[arg(long, default_value_t = 4)]
    seed: u64,
    #[arg(long)]
    features: String,
    #[arg(long)]
    db_backend: String,
    #[arg(long)]
    extraction_mode: String,
    #[arg(long)]
    lockfile: PathBuf,
    #[arg(long)]
    rustc_version: String,
    #[arg(long)]
    output: PathBuf,
}

#[derive(Deserialize)]
struct Suite {
    project: Project,
    queries: Vec<Query>,
    /// A query with a large answer, for the client that reads late.
    unread_query: Query,
    source_directory: String,
    bursts: Vec<Burst>,
}

#[derive(Deserialize)]
struct Project {
    url: String,
    commit: String,
}

#[derive(Deserialize)]
struct Query {
    id: String,
    tool: String,
    arguments: Value,
    /// Text that the answer must have, so that an empty answer is noticed.
    contains: String,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
struct Burst {
    files: usize,
    new_directory: bool,
}

/// The indexed project and everything that is needed to start servers for it.
struct Bench {
    iso: IsolatedEnv,
    project: PathBuf,
    binary: PathBuf,
    queries: Vec<Query>,
    source_directory: String,
    units: ProcUnits,
}

impl Bench {
    /// Starts a server. Its replies are not read yet.
    async fn start_unread(&self, watch: bool) -> Result<SharedMcp> {
        let mut command = isolated(&self.iso, &self.project, &self.binary);
        command
            .args(["serve", "--timings", "--path"])
            .arg(&self.project)
            .stderr(Stdio::null());
        if watch {
            command.arg("--watch");
        }
        let mut server = StdioMcp::spawn_server(command)?;
        server
            .initialize(
                "2025-03-26",
                "tokensave-bench",
                env!("CARGO_PKG_VERSION"),
                START_DEADLINE,
            )
            .await?;
        Ok(server.into_shared())
    }

    async fn start(&self, watch: bool) -> Result<SharedMcp> {
        let server = self.start_unread(watch).await?;
        server.start_reading();
        Ok(server)
    }

    /// The answers of a server without load, which must not change.
    async fn expected_answers(&self) -> Result<Vec<String>> {
        let server = self.start(false).await?;
        settle(&server).await?;
        let mut answers = Vec::new();
        for query in &self.queries {
            let first = ask(&server, &query.tool, &query.arguments).await?;
            let second = ask(&server, &query.tool, &query.arguments).await?;
            if first != second {
                return Err(format!("{}: two answers without load differ", query.id).into());
            }
            if !first.contains(&query.contains) {
                return Err(format!("{}: `{}` is missing", query.id, query.contains).into());
            }
            answers.push(first);
        }
        server.shutdown(STOP_DEADLINE).await?;
        Ok(answers)
    }

    /// Processor time of the servers and of the processes that they started.
    fn cpu_seconds(&self, servers: &[Arc<SharedMcp>]) -> f64 {
        servers
            .iter()
            .filter_map(|server| self.units.process(server.pid()?))
            .map(|process| process.cpu_s + process.finished_children_cpu_s)
            .sum()
    }

    /// Median time of the Git command that rc.8 starts three times for each tool
    /// call, also on a branch. It shows whether the machine was equally fast in all rounds.
    async fn git_command_ms(&self) -> Result<f64> {
        let mut times = Vec::new();
        for _ in 0..CONTROL_COMMANDS {
            let started = Instant::now();
            let mut command = isolated(&self.iso, &self.project, Path::new("git"));
            command.args(["symbolic-ref", "-q", "HEAD"]);
            process::output(command, CALL_DEADLINE).await?;
            times.push(started.elapsed().as_secs_f64() * 1000.0);
        }
        median(&times).map(round).ok_or("no control times".into())
    }

    async fn sync(&self) -> Result<Duration> {
        let started = Instant::now();
        checked(&self.iso, &self.project, &self.binary, &["sync"]).await?;
        Ok(started.elapsed())
    }
}

pub(crate) fn text(message: &Value) -> String {
    text_blocks(message).collect()
}

/// The server puts each warning in a block of its own in front of the answer.
pub(crate) fn text_without_warnings(message: &Value) -> String {
    text_blocks(message)
        .filter(|block| !block.starts_with("WARNING: "))
        .collect()
}

fn text_blocks(message: &Value) -> impl Iterator<Item = &str> {
    message["result"]["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|block| block["text"].as_str())
}

/// Calls a tool and returns the text of its answer without warnings.
async fn ask(server: &SharedMcp, tool: &str, arguments: &Value) -> Result<String> {
    let reply = server.call(tool, arguments, CALL_DEADLINE).await?;
    match response_error(&reply.message) {
        Some(error) => Err(format!("{tool}: {error}").into()),
        None => Ok(text_without_warnings(&reply.message)),
    }
}

async fn status(server: &SharedMcp) -> Result<Value> {
    Ok(serde_json::from_str(
        &ask(server, "tokensave_status", &json!({})).await?,
    )?)
}

/// Waits for the end of the sync that every server starts with.
pub(crate) async fn settle(server: &SharedMcp) -> Result<()> {
    let started = Instant::now();
    let mut quiet = 0;
    while quiet < 3 {
        if started.elapsed() > START_DEADLINE {
            return Err("the sync at the start did not end".into());
        }
        if status(server).await?["index_rebuild_in_progress"] == true {
            quiet = 0;
        } else {
            quiet += 1;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    Ok(())
}

#[derive(Debug, PartialEq)]
enum Outcome {
    Correct,
    /// Correct, after a warning that the index is being built or synced.
    CorrectWithWarning,
    Wrong,
}

fn judge(message: &Value, expected: &str) -> Outcome {
    let answer = text(message);
    if answer == expected {
        Outcome::Correct
    } else if message["result"]["_meta"]["index_building"] == true
        && answer.starts_with("WARNING: index: building.")
        && answer.ends_with(expected)
    {
        Outcome::CorrectWithWarning
    } else {
        Outcome::Wrong
    }
}

/// The queries of all clients. Each client takes the next one.
struct Schedule {
    order: Vec<usize>,
    next: AtomicUsize,
    /// Start again at the end of `order` until this is false.
    repeat: AtomicBool,
}

impl Schedule {
    /// `calls` queries with an equal share of each kind, in random order.
    fn new(calls: usize, queries: usize, seed: u64, repeat: bool) -> Self {
        let mut order: Vec<usize> = (0..calls).map(|call| call % queries).collect();
        shuffle(&mut order, seed);
        Self {
            order,
            next: AtomicUsize::new(0),
            repeat: AtomicBool::new(repeat),
        }
    }

    fn take(&self) -> Option<usize> {
        let position = self.next.fetch_add(1, Ordering::Relaxed);
        if position >= self.order.len() && !self.repeat.load(Ordering::Relaxed) {
            return None;
        }
        self.order.get(position % self.order.len()).copied()
    }
}

#[derive(Default)]
struct Calls {
    /// Times from the request to the complete reply, by query.
    round_trips: BTreeMap<String, Vec<Duration>>,
    handlers: Vec<Duration>,
    outside_handler: Vec<Duration>,
    bytes: usize,
    warnings: usize,
    problems: Vec<String>,
    problem_count: usize,
}

impl Calls {
    fn problem(&mut self, problem: String) {
        self.problem_count += 1;
        if self.problems.len() < MAX_PROBLEMS {
            self.problems.push(problem);
        }
    }

    fn add(&mut self, query: &Query, expected: &str, sent: Instant, reply: &Reply) {
        if let Some(error) = response_error(&reply.message) {
            return self.problem(format!("{}: {error}", query.id));
        }
        match judge(&reply.message, expected) {
            Outcome::Wrong => return self.problem(format!("{}: wrong answer", query.id)),
            Outcome::CorrectWithWarning => self.warnings += 1,
            Outcome::Correct => {}
        }
        let Some(microseconds) = reply.message["result"]["_meta"]["duration_us"].as_u64() else {
            return self.problem(format!("{}: no handler time", query.id));
        };
        let round_trip = reply.received.duration_since(sent);
        let handler = Duration::from_micros(microseconds);
        self.round_trips
            .entry(query.id.clone())
            .or_default()
            .push(round_trip);
        self.handlers.push(handler);
        self.outside_handler
            .push(round_trip.saturating_sub(handler));
        self.bytes += reply.bytes;
    }

    fn merge_problems(&mut self, other: Self) {
        self.problem_count += other.problem_count;
        self.problems.extend(other.problems);
        self.problems.truncate(MAX_PROBLEMS);
    }

    fn merge(&mut self, mut other: Self) {
        let round_trips = mem::take(&mut other.round_trips);
        for (query, times) in round_trips {
            self.round_trips.entry(query).or_default().extend(times);
        }
        self.handlers.append(&mut other.handlers);
        self.outside_handler.append(&mut other.outside_handler);
        self.bytes += other.bytes;
        self.warnings += other.warnings;
        self.merge_problems(other);
    }

    fn count(&self) -> usize {
        self.handlers.len()
    }

    fn report(&self) -> Value {
        let all: Vec<Duration> = self.round_trips.values().flatten().copied().collect();
        let by_query: BTreeMap<_, _> = self
            .round_trips
            .iter()
            .map(|(query, times)| (query, times_json(times)))
            .collect();
        json!({
            "round_trip": times_json(&all),
            "handler": times_json(&self.handlers),
            "outside_handler": times_json(&self.outside_handler),
            "round_trip_by_query": by_query,
            "bytes_per_answer": self.bytes / self.count().max(1),
            "answers_with_building_warning": self.warnings,
            "problems": {"count": self.problem_count, "examples": self.problems},
        })
    }
}

/// Percentiles only with enough samples: 20 for the 95th and 100 for the 99th.
pub(crate) fn times_json(times: &[Duration]) -> Option<Value> {
    if times.is_empty() {
        return None;
    }
    let summary = Summary::from_samples(times, 0);
    let ms = |microseconds: f64| round(microseconds / 1000.0);
    Some(json!({
        "samples": summary.samples,
        "p50_ms": ms(summary.p50_us),
        "p95_ms": summary.p95_reliable.then(|| ms(summary.p95_us)),
        "p99_ms": summary.p99_reliable.then(|| ms(summary.p99_us)),
        "max_ms": ms(summary.max_us),
    }))
}

fn round(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

/// Each client sends its next query as soon as it has the answer to the last one.
async fn run_clients(
    bench: &Bench,
    clients: &[Arc<SharedMcp>],
    expected: &[String],
    schedule: &Schedule,
) -> Calls {
    let client = |server: Arc<SharedMcp>| async move {
        let mut calls = Calls::default();
        while let Some(index) = schedule.take() {
            let query = &bench.queries[index];
            let sent = Instant::now();
            match server
                .call(&query.tool, &query.arguments, CALL_DEADLINE)
                .await
            {
                Ok(reply) => calls.add(query, &expected[index], sent, &reply),
                Err(error) => {
                    // The session may be broken, so this client stops.
                    calls.problem(error);
                    break;
                }
            }
        }
        calls
    };
    let mut total = Calls::default();
    let running = clients.iter().map(|server| client(Arc::clone(server)));
    for calls in futures_all(running).await {
        total.merge(calls);
    }
    total
}

/// Runs all futures on this task at the same time.
///
/// `JoinSet` would need `'static` futures, and these borrow the benchmark.
async fn futures_all<F: std::future::Future>(futures: impl Iterator<Item = F>) -> Vec<F::Output> {
    let mut pending: Vec<_> = futures.map(|future| (Box::pin(future), None)).collect();
    std::future::poll_fn(move |context| {
        let mut done = true;
        for (future, output) in &mut pending {
            if output.is_none() {
                match future.as_mut().poll(context) {
                    std::task::Poll::Ready(value) => *output = Some(value),
                    std::task::Poll::Pending => done = false,
                }
            }
        }
        if !done {
            return std::task::Poll::Pending;
        }
        std::task::Poll::Ready(pending.drain(..).filter_map(|(_, output)| output).collect())
    })
    .await
}

/// Highest memory and number of processes below the runner.
#[derive(Clone, Copy, Default, Serialize)]
struct Resources {
    rss_mib: f64,
    processes: usize,
}

struct ResourceMonitor {
    stop: mpsc::Sender<()>,
    thread: thread::JoinHandle<Resources>,
}

impl ResourceMonitor {
    fn start(units: ProcUnits) -> Self {
        let (stop, signal) = mpsc::channel();
        let thread = thread::spawn(move || {
            let mut highest = Resources::default();
            loop {
                let children = units.snapshot(std::process::id()).children;
                let rss: f64 = children.values().map(|child| child.process.rss_mib).sum();
                highest.rss_mib = highest.rss_mib.max(round(rss));
                highest.processes = highest.processes.max(children.len());
                if !matches!(
                    signal.recv_timeout(RESOURCE_INTERVAL),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    return highest;
                }
            }
        });
        Self { stop, thread }
    }

    fn finish(self) -> Result<Resources> {
        let _ = self.stop.send(());
        self.thread
            .join()
            .map_err(|_| "the resource monitor stopped".into())
    }
}

/// Stops the servers. An unclean exit is an error.
async fn stop_all(servers: Vec<Arc<SharedMcp>>) -> Result<()> {
    for server in servers {
        let server = Arc::try_unwrap(server).map_err(|_| "a server is still in use")?;
        server.shutdown(STOP_DEADLINE).await?;
    }
    Ok(())
}

pub async fn run(args: LoadArgs) -> std::result::Result<bool, String> {
    execute(args).await.map_err(|error| error.to_string())
}

async fn execute(args: LoadArgs) -> Result<bool> {
    if !cfg!(target_os = "linux") {
        return Err("mcp-load reads /proc and works only on Linux".into());
    }
    if args.clients.contains(&0) || args.calls == 0 || args.rounds == 0 {
        return Err("--clients, --calls and --rounds must be positive".into());
    }
    let suite: Suite = serde_json::from_str(SUITE)?;
    let binary = args.binary.canonicalize()?;
    let iso = IsolatedEnv::new("balanced")?;
    let project = iso.root().canonicalize()?.join("project");
    check_out(
        &iso,
        &project,
        args.source.as_deref(),
        &suite.project.url,
        &suite.project.commit,
    )
    .await?;
    // Agents normally work on a branch, and the server looks up its name.
    let git = Path::new("git");
    checked(&iso, &project, git, &["checkout", "-q", "-B", "main"]).await?;
    let version = checked(&iso, &project, &binary, &["--version"]).await?;
    println!("Indexing the project");
    checked(&iso, &project, &binary, &["init"]).await?;
    let units = ProcUnits::read(&iso).await?;
    let bench = Bench {
        iso,
        project,
        binary,
        queries: suite.queries,
        source_directory: suite.source_directory,
        units,
    };
    let expected = bench.expected_answers().await?;

    let parallel = measure_parallel(&args, &bench, &expected).await?;
    println!("Reading late");
    let unread = measure_unread(&bench, &suite.unread_query).await?;
    println!("Syncing during queries");
    let syncs = measure_syncs(&args, &bench, &expected).await?;
    println!("Changing files with the watcher");
    let watcher = measure_watcher(&args, &bench, &expected, &suite.bursts).await?;

    let mut problems = Vec::new();
    for (name, part) in [
        ("parallel", &parallel),
        ("late_reader", &unread),
        ("syncs", &syncs),
        ("watcher", &watcher),
    ] {
        collect_problems(name, part, &mut problems);
    }
    let hardware = HardwareInfo::collect();
    let report = json!({
        "schema": 1,
        "binary": version.trim(),
        "binary_sha256": file_sha256(&bench.binary).ok_or("could not hash the external binary")?,
        "lock_sha256": file_sha256(&args.lockfile).ok_or("could not hash the external lockfile")?,
        "build_features": args.features,
        "db_backend": args.db_backend,
        "extraction_mode": args.extraction_mode,
        "rustc": args.rustc_version,
        "runner_build": BuildInfo::current(),
        "hardware": {"os": hardware.os, "cpu": hardware.cpu_brand.unwrap_or_default(),
                     "logical_cpus": hardware.logical_cpus,
                     "memory_bytes": hardware.total_memory_bytes},
        "suite_sha256": hex::encode(Sha256::digest(SUITE)),
        "calls": args.calls,
        "rounds": args.rounds,
        "change_rounds": args.change_rounds,
        "bursts": args.bursts,
        "seed": args.seed,
        "parallel": parallel,
        "late_reader": unread,
        "syncs": syncs,
        "watcher": watcher,
        "problems": problems,
    });
    if let Some(parent) = args
        .output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    fs::write(&args.output, serde_json::to_string_pretty(&report)? + "\n")?;
    for problem in &problems {
        eprintln!("problem: {problem}");
    }
    Ok(problems.is_empty())
}

/// Finds every `problems` object with a count above zero.
fn collect_problems(path: &str, value: &Value, found: &mut Vec<String>) {
    match value {
        Value::Object(fields) => {
            for (name, field) in fields {
                if name == "problems" {
                    if field["count"] != 0 {
                        found.push(format!("{path}: {field}"));
                    }
                } else {
                    collect_problems(&format!("{path}/{name}"), field, found);
                }
            }
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                collect_problems(&format!("{path}/{index}"), item, found);
            }
        }
        _ => {}
    }
}

#[derive(Default)]
struct Level {
    calls: Calls,
    throughput: Vec<f64>,
    cores: Vec<f64>,
    resources: Resources,
    git_command_ms: Vec<f64>,
}

/// Several clients of one server, and one server process for each client.
async fn measure_parallel(args: &LoadArgs, bench: &Bench, expected: &[String]) -> Result<Value> {
    const LAYOUTS: [&str; 2] = ["one_server", "one_server_per_client"];
    let mut levels: BTreeMap<(usize, usize), Level> = BTreeMap::new();
    for round in 0..args.rounds {
        let mut order: Vec<(usize, usize)> = (0..LAYOUTS.len())
            .flat_map(|layout| args.clients.iter().map(move |&count| (layout, count)))
            .collect();
        shuffle(&mut order, args.seed.wrapping_add(round as u64));
        for (layout, count) in order {
            println!("Round {}: {}, {count} clients", round + 1, LAYOUTS[layout]);
            let mut servers = Vec::new();
            for _ in 0..if layout == 0 { 1 } else { count } {
                servers.push(Arc::new(bench.start(false).await?));
            }
            for server in &servers {
                settle(server).await?;
            }
            let clients: Vec<_> = servers.iter().cloned().cycle().take(count).collect();
            let level = levels.entry((layout, count)).or_default();
            // Every server answers each query twice before the measurement. The
            // problems count, but not the times.
            for server in &servers {
                let own = [Arc::clone(server)];
                for index in 0..bench.queries.len() {
                    let warm_up = Schedule {
                        order: vec![index; 2],
                        next: AtomicUsize::new(0),
                        repeat: AtomicBool::new(false),
                    };
                    let calls = run_clients(bench, &own, expected, &warm_up).await;
                    level.calls.merge_problems(calls);
                }
            }

            let seed = args.seed.wrapping_add((round * 100 + count) as u64);
            let schedule = Schedule::new(args.calls, bench.queries.len(), seed, false);
            let control = bench.git_command_ms().await?;
            let monitor = ResourceMonitor::start(bench.units);
            let cpu = bench.cpu_seconds(&servers);
            let started = Instant::now();
            let calls = run_clients(bench, &clients, expected, &schedule).await;
            let elapsed = started.elapsed().as_secs_f64();
            let cpu = bench.cpu_seconds(&servers) - cpu;
            let resources = monitor.finish()?;

            level.git_command_ms.push(control);
            level.throughput.push(calls.count() as f64 / elapsed);
            level.cores.push(cpu / elapsed);
            level.calls.merge(calls);
            level.resources.rss_mib = level.resources.rss_mib.max(resources.rss_mib);
            level.resources.processes = level.resources.processes.max(resources.processes);
            drop(clients);
            stop_all(servers).await?;
        }
    }
    let mut report: BTreeMap<&str, BTreeMap<usize, Value>> = BTreeMap::new();
    for ((layout, count), level) in &levels {
        let rounded = |values: &[f64]| values.iter().copied().map(round).collect::<Vec<_>>();
        let mut value = level.calls.report();
        value["calls_per_second"] = json!(median(&level.throughput).map(round));
        value["calls_per_second_by_round"] = json!(rounded(&level.throughput));
        value["cpu_cores_with_children"] = json!(median(&level.cores).map(round));
        value["git_command_ms_by_round"] = json!(level.git_command_ms);
        value["highest"] = json!(level.resources);
        report
            .entry(LAYOUTS[*layout])
            .or_default()
            .insert(*count, value);
    }
    Ok(json!(report))
}

/// One client sends many requests and reads the answers at once, or only after a pause.
///
/// The answers are large, so that a server that keeps them all would need
/// clearly more memory.
async fn measure_unread(bench: &Bench, query: &Query) -> Result<Value> {
    let server = bench.start(false).await?;
    settle(&server).await?;
    let expected = ask(&server, &query.tool, &query.arguments).await?;
    server.shutdown(STOP_DEADLINE).await?;
    if !expected.contains(&query.contains) {
        return Err(format!("{}: `{}` is missing", query.id, query.contains).into());
    }
    let mut report = BTreeMap::new();
    for (name, pause) in [
        ("reads_at_once", Duration::ZERO),
        ("reads_late", UNREAD_PAUSE),
    ] {
        let server = bench.start_unread(false).await?;
        let monitor = ResourceMonitor::start(bench.units);
        let started = Instant::now();
        let send = async {
            let mut sent = Vec::new();
            for _ in 0..UNREAD_REQUESTS {
                let time = Instant::now();
                let reply = server.send_call(&query.tool, &query.arguments).await?;
                sent.push((time, reply));
            }
            Ok::<_, String>((sent, started.elapsed()))
        };
        let read = async {
            tokio::time::sleep(pause).await;
            let rss = server
                .pid()
                .and_then(|pid| bench.units.process(pid))
                .map(|process| round(process.rss_mib));
            server.start_reading();
            rss
        };
        let (sent, rss_before_reading) = tokio::join!(send, read);
        let (sent, sending) = sent?;
        let mut calls = Calls::default();
        for (time, reply) in sent {
            match tokio::time::timeout(CALL_DEADLINE, reply).await {
                Ok(Ok(reply)) => calls.add(query, &expected, time, &reply),
                _ => calls.problem(format!("{}: no answer", query.id)),
            }
        }
        let all = started.elapsed();
        let resources = monitor.finish()?;
        server.shutdown(STOP_DEADLINE).await?;
        report.insert(
            name,
            json!({
                "requests": UNREAD_REQUESTS,
                "correct_answers": calls.count(),
                "bytes": calls.bytes,
                "all_sent_ms": round(sending.as_secs_f64() * 1000.0),
                "all_answered_ms": round(all.as_secs_f64() * 1000.0),
                "rss_mib_before_reading": rss_before_reading,
                "highest": resources,
                "problems": {"count": calls.problem_count, "examples": calls.problems},
            }),
        );
    }
    Ok(json!(report))
}

/// The files in which a search finds exactly `symbol`.
async fn files_with(server: &SharedMcp, symbol: &str) -> Result<BTreeSet<String>> {
    let answer = ask(
        server,
        "tokensave_search",
        &json!({"query": symbol, "limit": 5, "format": "json"}),
    )
    .await?;
    files_in_hits(&answer, symbol).ok_or_else(|| {
        let start: String = answer.chars().take(300).collect();
        format!("unreadable answer to a search for {symbol}: {start}").into()
    })
}

/// `None` if the answer is neither a list of hits nor the known empty result.
/// Text after the list is allowed.
fn files_in_hits(answer: &str, symbol: &str) -> Option<BTreeSet<String>> {
    let hits = if answer.starts_with("count: 0\n") {
        Vec::new()
    } else {
        serde_json::Deserializer::from_str(answer)
            .into_iter::<Vec<Value>>()
            .next()?
            .ok()?
    };
    Some(
        hits.iter()
            .filter(|hit| hit["name"] == symbol)
            .filter_map(|hit| hit["file"].as_str())
            .map(str::to_owned)
            .collect(),
    )
}

/// Another process adds, moves and deletes a file and syncs after each step,
/// while clients of one server send queries.
async fn measure_syncs(args: &LoadArgs, bench: &Bench, expected: &[String]) -> Result<Value> {
    let server = Arc::new(bench.start(false).await?);
    settle(&server).await?;
    let clients = vec![Arc::clone(&server); CLIENTS_DURING_SYNCS];
    let queries = bench.queries.len();
    let quiet = Schedule::new(args.calls, queries, args.seed, false);
    let quiet = run_clients(bench, &clients, expected, &quiet).await;

    let schedule = Schedule::new(args.calls, queries, args.seed, true);
    let change = async {
        let result = change_files(args, bench, &server).await;
        schedule.repeat.store(false, Ordering::Relaxed);
        result
    };
    let monitor = ResourceMonitor::start(bench.units);
    let (busy, changes) = tokio::join!(run_clients(bench, &clients, expected, &schedule), change);
    let resources = monitor.finish()?;
    let (syncs, stale) = changes?;
    drop(clients);
    stop_all(vec![server]).await?;
    Ok(json!({
        "clients": CLIENTS_DURING_SYNCS,
        "without_syncs": quiet.report(),
        "with_syncs": busy.report(),
        "highest": resources,
        "sync": times_json(&syncs),
        "searches_after_sync": {
            "checked": args.change_rounds * 3,
            "problems": {"count": stale.len(), "examples": stale},
        },
    }))
}

/// Returns the times of the syncs, and the searches that did not match the files.
async fn change_files(
    args: &LoadArgs,
    bench: &Bench,
    server: &SharedMcp,
) -> Result<(Vec<Duration>, Vec<String>)> {
    let mut syncs = Vec::new();
    let mut problems = Vec::new();
    for round in 0..args.change_rounds {
        let symbol = format!("zz_changed_{round}");
        let added = format!("{}/zz_added.py", bench.source_directory);
        let moved = format!("{}/zz_moved.py", bench.source_directory);
        for (step, file) in [
            ("add", Some(&added)),
            ("move", Some(&moved)),
            ("delete", None),
        ] {
            match step {
                "add" => fs::write(bench.project.join(&added), function(&symbol))?,
                "move" => fs::rename(bench.project.join(&added), bench.project.join(&moved))?,
                _ => fs::remove_file(bench.project.join(&moved))?,
            }
            syncs.push(bench.sync().await?);
            let found = files_with(server, &symbol).await?;
            if found != file.into_iter().cloned().collect() {
                problems.push(format!("{step} {symbol}: found in {found:?}"));
            }
        }
    }
    Ok((syncs, problems))
}

fn function(name: &str) -> String {
    format!("def {name}():\n    return 1\n")
}

/// The watcher starts in the background and can be active later than the index.
async fn wait_for_watcher(server: &SharedMcp) -> Result<()> {
    let started = Instant::now();
    while status(server).await?["server"]["filesystem_watch"]["state"] == "starting" {
        if started.elapsed() > START_DEADLINE {
            return Err("the watcher did not start".into());
        }
        tokio::time::sleep(VISIBLE_INTERVAL).await;
    }
    Ok(())
}

/// How long it takes until the changes of a burst are visible, with the watcher.
async fn measure_watcher(
    args: &LoadArgs,
    bench: &Bench,
    expected: &[String],
    kinds: &[Burst],
) -> Result<Value> {
    let server = bench.start(true).await?;
    settle(&server).await?;
    wait_for_watcher(&server).await?;
    let mut order: Vec<usize> = (0..args.bursts * kinds.len())
        .map(|burst| burst % kinds.len())
        .collect();
    shuffle(&mut order, args.seed);
    let mut results: Vec<(Vec<Value>, Vec<Duration>, Vec<Duration>)> =
        vec![Default::default(); kinds.len()];
    let mut problems = Vec::new();
    let monitor = ResourceMonitor::start(bench.units);
    for (burst, kind) in order.into_iter().enumerate() {
        let watch = |status: Value| status["server"]["filesystem_watch"].clone();
        let before = watch(status(&server).await?);
        if before["state"] != "active" {
            return Err(format!("the watcher is not active: {before}").into());
        }
        let measured = one_burst(bench, &server, kinds[kind], burst).await?;
        let after = watch(status(&server).await?);
        let change = |name: &str| {
            after[name]
                .as_u64()
                .zip(before[name].as_u64())
                .map(|(after, before)| after - before)
        };
        let (records, added, deleted) = &mut results[kind];
        records.push(json!({
            "burst": burst,
            "added_visible_ms": measured.added.map(|time| time.as_millis() as u64),
            "deleted_visible_ms": measured.deleted.map(|time| time.as_millis() as u64),
            "batches": change("batches"),
            "changed_paths": change("changed_paths"),
            "dropped_events": change("dropped_events"),
            "reconciliations": change("reconciliations"),
        }));
        match (measured.added, measured.deleted) {
            (Some(first), Some(second)) => {
                added.push(first);
                deleted.push(second);
            }
            _ => problems.push(format!(
                "burst {burst}: not visible after {} s",
                VISIBLE_DEADLINE.as_secs()
            )),
        }
        for (query, expected) in bench.queries.iter().zip(expected) {
            let reply = server
                .call(&query.tool, &query.arguments, CALL_DEADLINE)
                .await?;
            if response_error(&reply.message).is_some()
                || judge(&reply.message, expected) == Outcome::Wrong
            {
                problems.push(format!("burst {burst}: wrong answer to {}", query.id));
            }
        }
    }
    let resources = monitor.finish()?;
    server.shutdown(STOP_DEADLINE).await?;
    let bursts: Vec<Value> = kinds
        .iter()
        .zip(results)
        .map(|(kind, (records, added, deleted))| {
            json!({
                "kind": kind,
                "added_visible": times_json(&added),
                "deleted_visible": times_json(&deleted),
                "bursts": records,
            })
        })
        .collect();
    Ok(json!({
        "bursts": bursts,
        "highest": resources,
        "problems": {"count": problems.len(), "examples": problems},
    }))
}

struct Visible {
    added: Option<Duration>,
    deleted: Option<Duration>,
}

/// Adds the files of a burst, waits for them, deletes them and waits again.
async fn one_burst(
    bench: &Bench,
    server: &SharedMcp,
    kind: Burst,
    burst: usize,
) -> Result<Visible> {
    let sources = bench.project.join(&bench.source_directory);
    let directory = if kind.new_directory {
        sources.join(format!("zz_burst_{burst}"))
    } else {
        sources.clone()
    };
    if kind.new_directory {
        fs::create_dir(&directory)?;
    }
    let symbol = |file: usize| format!("zz_burst_{burst}_{file}");
    let path = |file: usize| directory.join(format!("{}.py", symbol(file)));
    let last = symbol(kind.files - 1);

    let started = Instant::now();
    for file in 0..kind.files {
        fs::write(path(file), function(&symbol(file)))?;
    }
    let added = wait_for_count(bench, server, &last, burst, kind.files, started).await?;
    let started = Instant::now();
    for file in 0..kind.files {
        fs::remove_file(path(file))?;
    }
    if kind.new_directory {
        fs::remove_dir(&directory)?;
    }
    let deleted = wait_for_count(bench, server, &last, burst, 0, started).await?;
    Ok(Visible { added, deleted })
}

/// Time until the index has exactly `count` functions of this burst. `None`
/// after the deadline.
///
/// Only the database is read while waiting: a tool call could sync the project
/// by itself, and the watcher would get the credit. A search checks the result.
async fn wait_for_count(
    bench: &Bench,
    server: &SharedMcp,
    last: &str,
    burst: usize,
    count: usize,
    started: Instant,
) -> Result<Option<Duration>> {
    let db = graph::open(&graph::database(&bench.project)?).await?;
    let pattern = format!("zz_burst_{burst}_*");
    while started.elapsed() < VISIBLE_DEADLINE {
        let mut rows = db
            .query(
                "SELECT count(*) FROM nodes WHERE kind = 'function' AND name GLOB ?",
                [pattern.as_str()],
            )
            .await?;
        let row = rows.next().await?.ok_or("missing count row")?;
        if row.get::<i64>(0)? == i64::try_from(count)? {
            let elapsed = started.elapsed();
            if files_with(server, last).await?.is_empty() == (count > 0) {
                return Err(format!("the search for {last} does not match the index").into());
            }
            return Ok(Some(elapsed));
        }
        tokio::time::sleep(VISIBLE_INTERVAL).await;
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_suite_is_valid() {
        let suite: Suite = serde_json::from_str(SUITE).unwrap();
        assert!(suite.bursts.iter().all(|burst| burst.files > 0));
        let ids: BTreeSet<_> = suite.queries.iter().map(|query| &query.id).collect();
        assert_eq!(ids.len(), suite.queries.len());
    }

    #[test]
    fn a_warning_is_allowed_only_before_the_whole_answer() {
        let message = |text: &str, building: bool| {
            json!({"result": {"content": [{"type": "text", "text": text}],
                              "_meta": {"index_building": building}}})
        };
        let warned = "WARNING: index: building. Wait.\n\nthe answer";
        assert_eq!(
            judge(&message("the answer", false), "the answer"),
            Outcome::Correct
        );
        assert_eq!(
            judge(&message(warned, true), "the answer"),
            Outcome::CorrectWithWarning
        );
        assert_eq!(judge(&message(warned, false), "the answer"), Outcome::Wrong);
        assert_eq!(
            judge(&message(warned, true), "the answer and more"),
            Outcome::Wrong
        );
    }

    #[test]
    fn a_schedule_has_an_equal_share_of_each_query() {
        let schedule = Schedule::new(8, 4, 1, false);
        let mut counts = [0; 4];
        while let Some(query) = schedule.take() {
            counts[query] += 1;
        }
        assert_eq!(counts, [2; 4]);

        let repeated = Schedule::new(2, 2, 1, true);
        assert!((0..10).all(|_| repeated.take().is_some()));
        repeated.repeat.store(false, Ordering::Relaxed);
        assert_eq!(repeated.take(), None);
    }

    #[test]
    fn failed_and_wrong_calls_are_not_samples() {
        let query = Query {
            id: "search".into(),
            tool: "tokensave_search".into(),
            arguments: json!({}),
            contains: String::new(),
        };
        let mut calls = Calls::default();
        let sent = Instant::now();
        for message in [
            json!({"error": {"code": -1}}),
            json!({"result": {"isError": true}}),
            json!({"result": {"content": [{"text": "other"}], "_meta": {"duration_us": 5}}}),
            json!({"result": {"content": [{"text": "answer"}]}}),
            json!({"result": {"content": [{"text": "answer"}], "_meta": {"duration_us": 5}}}),
        ] {
            let reply = Reply {
                message,
                bytes: 10,
                received: sent + Duration::from_millis(1),
            };
            calls.add(&query, "answer", sent, &reply);
        }
        assert_eq!((calls.count(), calls.problem_count), (1, 4));
        let mut found = Vec::new();
        collect_problems("part", &json!([{"level": calls.report()}]), &mut found);
        assert_eq!(found.len(), 1);
    }

    #[test]
    fn only_exact_names_count_as_found() {
        let hits = r#"[{"name":"zz_1","file":"a.py"},{"name":"zz_10","file":"b.py"}]"#;
        let found = Some(BTreeSet::from(["a.py".into()]));
        assert_eq!(files_in_hits(hits, "zz_1"), found);
        let with_note = format!("{hits}\n\nnote");
        assert_eq!(files_in_hits(&with_note, "zz_1"), found);
        let empty = Some(BTreeSet::new());
        assert_eq!(files_in_hits("count: 0\n\nfallback", "zz_1"), empty);
        assert_eq!(files_in_hits("[]", "zz_1"), empty);
        let warning = "WARNING: index: building. Wait.";
        assert_eq!(files_in_hits(warning, "zz_1"), None);
        let message = json!({"result": {"content": [
            {"type": "text", "text": warning},
            {"type": "text", "text": hits},
        ]}});
        assert_eq!(text(&message), format!("{warning}{hits}"));
        assert_eq!(text_without_warnings(&message), hits);
    }
}
