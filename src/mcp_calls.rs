//! Startup, the first call and single warm calls of an MCP server, with one
//! project and with several.
//!
//! Every answer must have known names, and must be the same each time. A wrong
//! answer or a failed call is reported as a problem and is never a timing sample.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use clap::Args;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::isolation::IsolatedEnv;
use crate::manifest::{file_sha256, BuildInfo, HardwareInfo};
use crate::mcp_load::{settle, text, text_without_warnings, times_json};
use crate::plugin_hooks::{check_out, checked, isolated};
use crate::shared_mcp::SharedMcp;
use crate::stats::shuffle;
use crate::stdio_mcp::{response_error, StdioMcp};

const SUITE: &str = include_str!("../benchmarks/mcp-calls/suite.json");
const DEADLINE: Duration = Duration::from_secs(60);
/// A server with a running sync gives up waiting for it after 5 s.
const STOP_DEADLINE: Duration = Duration::from_secs(20);
/// Part of the warning about projects that are missing in an answer.
const MISSING_PROJECT: &str = "root(s) could not be queried";
/// Examples of each problem in the report.
const MAX_PROBLEMS: usize = 5;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Args)]
pub struct CallsArgs {
    #[arg(long = "external-bin")]
    binary: PathBuf,
    /// Local clone of the project.
    #[arg(long)]
    source: Option<PathBuf>,
    /// Servers to start for each project. The 95th percentile needs 20.
    #[arg(long, default_value_t = 30)]
    starts: usize,
    /// Warm calls of each kind. The 99th percentile needs 100.
    #[arg(long, default_value_t = 200)]
    calls: usize,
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
    other_projects: BTreeMap<String, Project>,
    small_project: SmallProject,
    first_call: FirstCalls,
    calls: Vec<Query>,
}

#[derive(Deserialize)]
struct Project {
    url: String,
    commit: String,
}

#[derive(Deserialize)]
struct SmallProject {
    file: String,
    text: String,
}

#[derive(Deserialize)]
struct FirstCalls {
    small: Query,
    large: Query,
}

#[derive(Deserialize)]
struct Query {
    id: String,
    tool: String,
    arguments: Value,
    /// Names of other projects to search. The empty name is the server's own.
    #[serde(default)]
    roots: Vec<String>,
    /// Texts that the answer must have.
    contains: Vec<String>,
    /// Whether each answer must be the same as the first one.
    #[serde(default = "yes")]
    same_answer: bool,
    /// Whether the server reports its own time for this call.
    #[serde(default = "yes")]
    handler_time: bool,
}

fn yes() -> bool {
    true
}

impl Query {
    /// Adds the paths of the other projects. One is a string, several are a list.
    fn select_roots(&mut self, directory: &Path) -> Result<()> {
        let paths: Vec<Value> = self
            .roots
            .iter()
            .map(|name| json!(directory.join(directory_name(name))))
            .collect();
        let arguments = self.arguments.as_object_mut().ok_or("no arguments")?;
        match paths.as_slice() {
            [] => {}
            [path] => {
                arguments.insert("graph_root".into(), path.clone());
            }
            _ => {
                arguments.insert("graph_root".into(), Value::Array(paths));
            }
        }
        Ok(())
    }

    /// Why the answer is wrong, or `None` if it is right.
    fn problem(&self, answer: &str, first: Option<&str>) -> Option<String> {
        if let Some(missing) = self.contains.iter().find(|text| !answer.contains(*text)) {
            return Some(format!("{}: `{missing}` is missing", self.id));
        }
        (self.same_answer && first.is_some_and(|first| first != answer))
            .then(|| format!("{}: the answer changed", self.id))
    }
}

impl Query {
    /// Why a reply is an error or a wrong answer, or `None` if it is right.
    fn reply_problem(&self, message: &Value, first: Option<&str>) -> Option<String> {
        if let Some(error) = response_error(message) {
            return Some(format!("{}: {error}", self.id));
        }
        // The server leaves out a project that fails, and only warns about it.
        if text(message).contains(MISSING_PROJECT) {
            return Some(format!("{}: a project did not answer", self.id));
        }
        self.problem(&text_without_warnings(message), first)
    }
}

fn directory_name(project: &str) -> &str {
    if project.is_empty() {
        "large"
    } else {
        project
    }
}

/// Timing samples of right answers, and problems.
#[derive(Default)]
struct Calls {
    round_trips: Vec<Duration>,
    handlers: Vec<Duration>,
    outside_handler: Vec<Duration>,
    bytes: usize,
    /// Right answers with a warning in front, such as a running sync.
    warnings: usize,
    problem_count: usize,
    problems: Vec<String>,
}

impl Calls {
    fn problem(&mut self, problem: String) {
        self.problem_count += 1;
        if self.problems.len() < MAX_PROBLEMS {
            self.problems.push(problem);
        }
    }

    /// Calls the server and checks the answer against the first one. Without
    /// any reply the session may be broken, so that is an error.
    async fn measure(
        &mut self,
        server: &SharedMcp,
        query: &Query,
        first: Option<&str>,
    ) -> Result<()> {
        let sent = Instant::now();
        let reply = server
            .call(&query.tool, &query.arguments, DEADLINE)
            .await
            .map_err(|error| format!("{}: {error}", query.id))?;
        let round_trip = reply.received.duration_since(sent);
        if let Some(problem) = query.reply_problem(&reply.message, first) {
            self.problem(problem);
            return Ok(());
        }
        if query.handler_time {
            let Some(microseconds) = reply.message["result"]["_meta"]["duration_us"].as_u64()
            else {
                self.problem(format!("{}: no handler time", query.id));
                return Ok(());
            };
            let handler = Duration::from_micros(microseconds);
            self.handlers.push(handler);
            self.outside_handler
                .push(round_trip.saturating_sub(handler));
        }
        self.round_trips.push(round_trip);
        self.bytes += reply.bytes;
        self.warnings += usize::from(text(&reply.message).starts_with("WARNING: "));
        Ok(())
    }

    fn report(&self) -> Value {
        json!({
            "round_trip": times_json(&self.round_trips),
            "handler": times_json(&self.handlers),
            "outside_handler": times_json(&self.outside_handler),
            "bytes_per_answer": self.bytes / self.round_trips.len().max(1),
            "answers_with_warning": self.warnings,
            "problems": {"count": self.problem_count, "examples": self.problems},
        })
    }
}

struct Bench {
    iso: IsolatedEnv,
    binary: PathBuf,
    projects: PathBuf,
}

/// A server that has just been started.
struct Started {
    server: SharedMcp,
    /// From the start of the process to the answer to `initialize`.
    initialized: Duration,
    list_tools: Duration,
    tools: Value,
}

impl Bench {
    async fn start(&self, project: &str) -> Result<Started> {
        let directory = self.projects.join(directory_name(project));
        let mut command = isolated(&self.iso, &directory, &self.binary);
        command
            .args(["serve", "--timings", "--path"])
            .arg(&directory)
            .stderr(Stdio::null());
        let started = Instant::now();
        let mut server = StdioMcp::spawn_server(command)?;
        server
            .initialize(
                "2025-03-26",
                "tokensave-bench",
                env!("CARGO_PKG_VERSION"),
                DEADLINE,
            )
            .await?;
        let initialized = started.elapsed();
        let asked = Instant::now();
        let reply = server
            .request_with_timeout("tools/list", json!({}), DEADLINE)
            .await?;
        let list_tools = asked.elapsed();
        if let Some(error) = response_error(&reply) {
            return Err(format!("tools/list: {error}").into());
        }
        let tools = reply["result"]["tools"].clone();
        if tools.as_array().is_none_or(Vec::is_empty) {
            return Err("tools/list: no tools".into());
        }
        let server = server.into_shared();
        server.start_reading();
        Ok(Started {
            server,
            initialized,
            list_tools,
            tools,
        })
    }

    async fn index(&self, project: &str) -> Result<()> {
        let directory = self.projects.join(project);
        // Agents normally work on a branch, and the server looks up its name.
        let git = Path::new("git");
        checked(
            &self.iso,
            &directory,
            git,
            &["checkout", "-q", "-B", "main"],
        )
        .await?;
        checked(&self.iso, &directory, &self.binary, &["init"]).await?;
        Ok(())
    }

    /// A Git repository with one file.
    async fn create_small(&self, small: &SmallProject) -> Result<()> {
        let directory = self.projects.join("small");
        fs::create_dir(&directory)?;
        fs::write(directory.join(&small.file), &small.text)?;
        let git = Path::new("git");
        for args in [
            &["init", "-q"][..],
            &["add", "."],
            &[
                "-c",
                "user.name=bench",
                "-c",
                "user.email=bench@example.invalid",
                "commit",
                "-q",
                "-m",
                "One file",
            ],
        ] {
            checked(&self.iso, &directory, git, args).await?;
        }
        Ok(())
    }
}

pub async fn run(args: CallsArgs) -> std::result::Result<bool, String> {
    execute(args).await.map_err(|error| error.to_string())
}

async fn execute(args: CallsArgs) -> Result<bool> {
    if args.starts == 0 || args.calls == 0 {
        return Err("--starts and --calls must be positive".into());
    }
    let mut suite: Suite = serde_json::from_str(SUITE)?;
    let binary = args.binary.canonicalize()?;
    let iso = IsolatedEnv::new("balanced")?;
    let projects = iso.root().canonicalize()?.join("projects");
    fs::create_dir(&projects)?;
    let bench = Bench {
        iso,
        binary,
        projects,
    };
    let version = checked(&bench.iso, &bench.projects, &bench.binary, &["--version"]).await?;
    println!("Indexing the projects");
    let large = bench.projects.join("large");
    let Project { url, commit } = &suite.project;
    check_out(&bench.iso, &large, args.source.as_deref(), url, commit).await?;
    bench.index("large").await?;
    for (name, Project { url, commit }) in &suite.other_projects {
        check_out(&bench.iso, &bench.projects.join(name), None, url, commit).await?;
        bench.index(name).await?;
    }
    bench.create_small(&suite.small_project).await?;
    bench.index("small").await?;
    for query in &mut suite.calls {
        query.select_roots(&bench.projects)?;
    }

    println!("Starting servers");
    let startup = measure_starts(&args, &bench, &suite.first_call).await?;
    println!("Calling a warm server");
    let (warm, footprint) = measure_warm(&args, &bench, &suite.calls).await?;

    let mut problems = Vec::new();
    for (part, reports) in [("startup", &startup), ("warm", &warm)] {
        for (name, report) in reports {
            for calls in [report, &report["first_call"], &report["second_call"]] {
                if calls["problems"]["count"].as_u64().unwrap_or(0) > 0 {
                    problems.push(format!("{part}, {name}: {}", calls["problems"]));
                }
            }
        }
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
        "starts": args.starts,
        "calls": args.calls,
        "seed": args.seed,
        "startup": startup,
        "warm": warm,
        "tool_descriptions": footprint,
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

#[derive(Default)]
struct Starts {
    initialized: Vec<Duration>,
    list_tools: Vec<Duration>,
    /// From the start of the process to the first answer.
    until_answer: Vec<Duration>,
    first_call: Calls,
    second_call: Calls,
}

/// The answer that all later ones must match.
async fn first_answer(server: &SharedMcp, query: &Query) -> Result<String> {
    let reply = server.call(&query.tool, &query.arguments, DEADLINE).await?;
    match query.reply_problem(&reply.message, None) {
        Some(problem) => Err(problem.into()),
        None => Ok(text_without_warnings(&reply.message)),
    }
}

/// Starts a new server for each sample. The files are in the page cache, as
/// they are after the index was made.
async fn measure_starts(
    args: &CallsArgs,
    bench: &Bench,
    queries: &FirstCalls,
) -> Result<BTreeMap<String, Value>> {
    let projects = [("small", &queries.small), ("large", &queries.large)];
    let mut starts: [Starts; 2] = Default::default();
    let mut answers = [None, None];
    // The first server of each project only gives the expected answer.
    for round in 0..=args.starts {
        let mut order = [0, 1];
        shuffle(&mut order, args.seed.wrapping_add(round as u64));
        for index in order {
            let (project, query) = projects[index];
            let sample = &mut starts[index];
            let started = bench.start(project).await?;
            if answers[index].is_none() {
                settle(&started.server).await?;
                answers[index] = Some(first_answer(&started.server, query).await?);
                started.server.shutdown(STOP_DEADLINE).await?;
                continue;
            }
            let expected = answers[index].as_deref();
            sample
                .first_call
                .measure(&started.server, query, expected)
                .await?;
            if let Some(first) = sample.first_call.round_trips.last() {
                sample
                    .until_answer
                    .push(started.initialized + started.list_tools + *first);
            }
            sample
                .second_call
                .measure(&started.server, query, expected)
                .await?;
            sample.initialized.push(started.initialized);
            sample.list_tools.push(started.list_tools);
            started.server.shutdown(STOP_DEADLINE).await?;
        }
    }
    Ok(projects
        .iter()
        .zip(&starts)
        .map(|((project, _), starts)| {
            let report = json!({
                "initialized": times_json(&starts.initialized),
                "list_tools": times_json(&starts.list_tools),
                "until_first_answer": times_json(&starts.until_answer),
                "first_call": starts.first_call.report(),
                "second_call": starts.second_call.report(),
            });
            ((*project).to_owned(), report)
        })
        .collect())
}

/// One client and one server. The kinds of calls are mixed in random order, so
/// that a slower machine affects all of them.
async fn measure_warm(
    args: &CallsArgs,
    bench: &Bench,
    queries: &[Query],
) -> Result<(BTreeMap<String, Value>, Value)> {
    let Started { server, tools, .. } = bench.start("large").await?;
    settle(&server).await?;
    let mut answers = Vec::new();
    for query in queries {
        answers.push(first_answer(&server, query).await?);
    }
    let mut order: Vec<usize> = (0..args.calls * queries.len())
        .map(|call| call % queries.len())
        .collect();
    shuffle(&mut order, args.seed);
    let mut calls: Vec<Calls> = queries.iter().map(|_| Calls::default()).collect();
    for index in order {
        calls[index]
            .measure(&server, &queries[index], Some(&answers[index]))
            .await?;
    }
    server.shutdown(STOP_DEADLINE).await?;
    let footprint = json!({
        "tools": tools.as_array().map(Vec::len),
        "bytes": serde_json::to_string(&tools)?.len(),
    });
    let reports = queries
        .iter()
        .zip(&calls)
        .map(|(query, calls)| (query.id.clone(), calls.report()))
        .collect();
    Ok((reports, footprint))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(value: Value) -> Query {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn the_suite_is_valid_and_every_root_is_known() {
        let suite: Suite = serde_json::from_str(SUITE).unwrap();
        for query in &suite.calls {
            assert!(!query.contains.is_empty(), "{}", query.id);
            for root in &query.roots {
                assert!(root.is_empty() || suite.other_projects.contains_key(root));
            }
        }
    }

    #[test]
    fn one_root_is_a_string_and_several_are_a_list() {
        let base = json!({"id": "s", "tool": "t", "arguments": {}, "contains": ["x"]});
        let select = |roots: Value| {
            let mut value = base.clone();
            value["roots"] = roots;
            let mut query = query(value);
            query.select_roots(Path::new("/p")).unwrap();
            query.arguments
        };
        assert_eq!(select(json!([])), json!({}));
        assert_eq!(select(json!(["a"])), json!({"graph_root": "/p/a"}));
        assert_eq!(
            select(json!(["", "a"])),
            json!({"graph_root": ["/p/large", "/p/a"]})
        );
    }

    #[test]
    fn wrong_and_changed_answers_are_problems() {
        let mut query = query(json!({
            "id": "s", "tool": "t", "arguments": {}, "contains": ["a", "b"]
        }));
        assert_eq!(query.problem("a b", None), None);
        assert_eq!(query.problem("a b", Some("a b")), None);
        assert!(query.problem("a", None).is_some());
        assert!(query.problem("a b c", Some("a b")).is_some());
        let reply = |texts: &[&str]| {
            let blocks: Vec<Value> = texts.iter().map(|text| json!({"text": text})).collect();
            json!({"result": {"content": blocks}})
        };
        assert_eq!(
            query.reply_problem(&reply(&["WARNING: old", "a b"]), Some("a b")),
            None
        );
        let missing = reply(&["a b", "WARNING: 1 root(s) could not be queried"]);
        assert!(query.reply_problem(&missing, None).is_some());
        let error = json!({"error": {"code": 1, "message": "no"}});
        assert!(query.reply_problem(&error, None).is_some());
        query.same_answer = false;
        assert_eq!(query.problem("a b c", Some("a b")), None);
    }
}
