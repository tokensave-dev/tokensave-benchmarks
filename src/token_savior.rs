//! Compare TokenSave with Token-Savior on pinned Python repositories.
//!
//! Both tools run as external MCP servers over stdio. Symbols are sampled from
//! the source text, so neither tool's index decides what is measured.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use clap::Args;
use regex::Regex;
use serde_json::{json, Map, Value};

use crate::corpus_bench::graph;
use crate::isolation::IsolatedEnv;
use crate::manifest::{file_sha256, BuildInfo, HardwareInfo};
use crate::mcp_footprint::{checked_output, checkout, isolated_git, milliseconds};
use crate::proc_tree::{ProcUnits, Sampler};
use crate::process;
use crate::stats::{median, shuffle};
use crate::stdio_mcp::{response_error, StdioMcp};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const INITIALIZE_DEADLINE: Duration = Duration::from_secs(30);
const INDEX_DEADLINE: Duration = Duration::from_secs(1800);
const QUERY_DEADLINE: Duration = Duration::from_secs(120);
const STDERR_LOG: &str = "server.stderr";
const SAMPLE_SIZE: usize = 10;
const QUERIES: [&str; 3] = ["find_symbol", "get_function_source", "get_change_impact"];
const DISCLOSURES: [&str; 5] = [
    "Both tools run over stdio MCP. TokenSave also reports its handler time.",
    "Peak memory is the sampled RSS of each process tree while it builds the first index. Shared pages count once per process and short peaks can be missed.",
    "Token-Savior's warm reindex is a second full rebuild in the same server. TokenSave's is an incremental sync with no changes.",
    "TokenSave's change impact includes the search that resolves the name to a node ID.",
    "Tool errors, including unknown symbols, and answers that are empty or about another symbol or file are listed as errors and excluded from timings. OS file caches are not flushed.",
];

struct Repository {
    name: &'static str,
    url: &'static str,
    tag: &'static str,
    commit: &'static str,
}

const REPOSITORIES: [Repository; 2] = [
    Repository {
        name: "fastapi",
        url: "https://github.com/fastapi/fastapi.git",
        tag: "0.165.2",
        commit: "0124309edd2a59c8413716739e267c4f4e6e2d14",
    },
    Repository {
        name: "cpython",
        url: "https://github.com/python/cpython.git",
        tag: "v3.13.3",
        commit: "6280bb547840b609feedb78887c6491af75548e8",
    },
];

#[derive(Args)]
pub struct TokenSaviorArgs {
    /// TokenSave CLI. Omit it to skip the TokenSave column.
    #[arg(
        long,
        requires = "build_metadata",
        required_unless_present = "token_savior_bin"
    )]
    external_bin: Option<PathBuf>,
    /// The token-savior MCP server. Omit it to skip the Token-Savior column.
    #[arg(long)]
    token_savior_bin: Option<PathBuf>,
    #[arg(long, num_args = 1.., value_parser = ["fastapi", "cpython"], default_values = ["fastapi", "cpython"])]
    repos: Vec<String>,
    /// Directory of local clones named after the repositories.
    #[arg(long)]
    sources: Option<PathBuf>,
    #[arg(long)]
    output: PathBuf,
    #[arg(long, default_value_t = 42)]
    seed: u64,
    #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u32).range(1..))]
    repeats: u32,
    #[arg(long, default_value = "balanced", value_parser = ["low", "balanced", "performance"])]
    cpu_usage: String,
    /// JSON with build_features, db_backend, extraction_mode, lock_sha256 and
    /// rustc for the TokenSave CLI.
    #[arg(long)]
    build_metadata: Option<PathBuf>,
}

#[derive(Clone, Copy)]
enum Tool {
    TokenSave,
    TokenSavior,
}

impl Tool {
    fn key(self) -> &'static str {
        match self {
            Self::TokenSave => "tokensave",
            Self::TokenSavior => "token_savior",
        }
    }
}

struct Symbol {
    name: String,
    file: String,
}

pub async fn run(args: TokenSaviorArgs) -> std::result::Result<bool, String> {
    execute(args).await.map_err(|error| error.to_string())
}

async fn execute(args: TokenSaviorArgs) -> Result<bool> {
    if !cfg!(target_os = "linux") {
        return Err("process sampling requires Linux /proc".into());
    }
    let mut tools = Vec::new();
    for (tool, binary) in [
        (Tool::TokenSavior, &args.token_savior_bin),
        (Tool::TokenSave, &args.external_bin),
    ] {
        if let Some(binary) = binary {
            // Keep the path as given. A virtual environment needs its own path.
            tools.push((tool, std::path::absolute(binary)?));
        }
    }
    let metadata = args
        .build_metadata
        .as_ref()
        .map(read_metadata)
        .transpose()?;
    let iso = IsolatedEnv::new(&args.cpu_usage)?;
    let units = ProcUnits::read(&iso).await?;
    let mut binaries = Map::new();
    for (tool, binary) in &tools {
        let mut info =
            json!({"sha256": file_sha256(binary).ok_or("could not hash external binary")?});
        match tool {
            Tool::TokenSave => {
                let mut command = Command::new(binary);
                iso.configure_command(&mut command);
                info["version"] = json!(checked_output(command.arg("--version")).await?.trim());
                info["build"] = json!(metadata);
            }
            Tool::TokenSavior => info["packages"] = json!(python_packages(binary)),
        }
        binaries.insert(tool.key().into(), info);
    }

    fs::create_dir_all(&args.output)?;
    let mut results = Vec::new();
    let mut sizes = Map::new();
    let mut complete = true;
    for repository in REPOSITORIES
        .iter()
        .filter(|repo| args.repos.iter().any(|name| name == repo.name))
    {
        let source = iso.root().join(repository.name);
        fetch(repository, args.sources.as_deref(), &source, &iso).await?;
        let (naive_bytes, symbols) = sample_symbols(&source, args.seed)?;
        sizes.insert(repository.name.into(), json!(naive_bytes));
        let mut trials = BTreeMap::<&str, Vec<Value>>::new();
        for repeat in 0..args.repeats {
            let mut order: Vec<_> = tools.iter().collect();
            if repeat % 2 == 1 {
                order.reverse();
            }
            for (tool, binary) in order {
                eprintln!("[bench] {} {} trial {repeat}", repository.name, tool.key());
                let trial_env = IsolatedEnv::new(&args.cpu_usage)?;
                let project = trial_env.root().join(repository.name);
                checkout(&source, repository.commit, &project, &trial_env).await?;
                let trial = match tool {
                    Tool::TokenSave => {
                        tokensave(binary, &project, &trial_env, units, &symbols).await
                    }
                    Tool::TokenSavior => {
                        token_savior(binary, &project, &trial_env, units, &symbols).await
                    }
                };
                let trial = trial.unwrap_or_else(|error| {
                    complete = false;
                    let log = fs::read_to_string(trial_env.root().join(STDERR_LOG)).ok();
                    let last = log.as_deref().and_then(|log| log.trim_end().lines().last());
                    json!({"error": error.to_string(), "server_stderr": last})
                });
                trials.entry(tool.key()).or_default().push(trial);
            }
        }
        let mut entry = json!({
            "repo": repository.name, "url": repository.url, "ref": repository.tag, "commit": repository.commit,
            "symbols": symbols.iter().map(|symbol| json!({"name": symbol.name, "file": symbol.file})).collect::<Vec<_>>(),
        });
        for (tool, trials) in trials {
            entry[tool] = json!({"median": medians(&trials), "trials": trials});
        }
        results.push(entry);
    }

    let hardware = HardwareInfo::collect();
    let report = json!({
        "schema": "tokensave-vs-tokensavior/3",
        "host": {"platform": hardware.os, "cpus": hardware.logical_cpus},
        "hardware": hardware,
        "runner_build": BuildInfo::current(),
        "binaries": binaries,
        "seed": args.seed,
        "repeats": args.repeats,
        "query_warmup": 1,
        "cpu_usage": args.cpu_usage,
        "cache_state": "warm-os-cold-index",
        "memory_method": "sampled_process_tree_rss_bytes",
        "disclosures": DISCLOSURES,
        "results": results,
        "naive_source_size_bytes": sizes,
    });
    fs::write(
        args.output.join("comparison-results.json"),
        serde_json::to_string_pretty(&report)? + "\n",
    )?;
    let markdown = render(&report);
    fs::write(args.output.join("comparison-report.md"), &markdown)?;
    print!("{markdown}");
    Ok(complete)
}

pub(crate) fn read_metadata(path: &PathBuf) -> Result<Value> {
    let metadata: Value = serde_json::from_slice(&fs::read(path)?)?;
    for field in [
        "build_features",
        "db_backend",
        "extraction_mode",
        "lock_sha256",
        "rustc",
    ] {
        if metadata[field].as_str().is_none_or(str::is_empty) {
            return Err(format!("build metadata requires {field}").into());
        }
    }
    Ok(metadata)
}

/// Versions of token-savior and the MCP SDK in the server's virtual environment.
fn python_packages(binary: &Path) -> BTreeMap<String, String> {
    let mut packages = BTreeMap::new();
    let Some(lib) = binary
        .parent()
        .and_then(Path::parent)
        .map(|root| root.join("lib"))
    else {
        return packages;
    };
    for python in fs::read_dir(lib).into_iter().flatten().flatten() {
        let site = python.path().join("site-packages");
        for entry in fs::read_dir(site).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some((package, version)) = name
                .strip_suffix(".dist-info")
                .and_then(|name| name.split_once('-'))
            {
                if ["token_savior", "mcp"].contains(&package) {
                    packages.insert(package.into(), version.into());
                }
            }
        }
    }
    packages
}

async fn fetch(
    repository: &Repository,
    sources: Option<&Path>,
    destination: &Path,
    iso: &IsolatedEnv,
) -> Result<()> {
    let source = match sources {
        Some(sources) => sources
            .join(repository.name)
            .canonicalize()?
            .into_os_string(),
        None => repository.url.into(),
    };
    fs::create_dir(destination)?;
    checked_output(isolated_git(iso, destination).args(["init", "-q"])).await?;
    checked_output(isolated_git(iso, destination).args([
        OsStr::new("fetch"),
        OsStr::new("-q"),
        OsStr::new("--depth=1"),
        OsStr::new("--"),
        &source,
        OsStr::new(repository.commit),
    ]))
    .await?;
    let revision = repository.commit;
    checked_output(isolated_git(iso, destination).args(["checkout", "-q", "--detach", revision]))
        .await?;
    Ok(())
}

/// Total Python source bytes, and functions defined once and used elsewhere.
fn sample_symbols(root: &Path, seed: u64) -> Result<(u64, Vec<Symbol>)> {
    let definition = Regex::new(r"(?m)^([ \t]*)(?:async[ \t]+)?(def|class)[ \t]+(\w+)")?;
    let word = Regex::new(r"\w+")?;
    let mut files = Vec::new();
    python_files(root, &mut files)?;
    let mut bytes = 0;
    let mut definitions = BTreeMap::<String, (usize, Option<String>)>::new();
    let mut uses = HashMap::<String, usize>::new();
    for path in files {
        let content = fs::read(&path)?;
        bytes += content.len() as u64;
        let text = String::from_utf8_lossy(&content);
        let file = path.strip_prefix(root)?.to_string_lossy().into_owned();
        for found in definition.captures_iter(&text) {
            let (count, location) = definitions.entry(found[3].to_owned()).or_default();
            *count += 1;
            *location = (found[1].is_empty() && &found[2] == "def").then(|| file.clone());
        }
        for found in word.find_iter(&text) {
            if let Some(count) = uses.get_mut(found.as_str()) {
                *count += 1;
            } else {
                uses.insert(found.as_str().to_owned(), 1);
            }
        }
    }
    let mut symbols: Vec<_> = definitions
        .into_iter()
        .filter(|(name, (count, _))| *count == 1 && uses.get(name).is_some_and(|uses| *uses > 1))
        .filter_map(|(name, (_, file))| Some(Symbol { name, file: file? }))
        .collect();
    shuffle(&mut symbols, seed);
    symbols.truncate(SAMPLE_SIZE);
    if symbols.is_empty() {
        return Err("no uniquely defined functions to sample".into());
    }
    Ok((bytes, symbols))
}

fn python_files(directory: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let path = entry.path();
        if kind.is_dir() && entry.file_name() != ".git" {
            python_files(&path, files)?;
        } else if kind.is_file() && path.extension() == Some("py".as_ref()) {
            files.push(path);
        }
    }
    Ok(())
}

async fn token_savior(
    binary: &Path,
    project: &Path,
    iso: &IsolatedEnv,
    units: ProcUnits,
    symbols: &[Symbol],
) -> Result<Value> {
    let mut command = Command::new(binary);
    iso.configure_command(&mut command);
    for name in [
        "WORKSPACE_ROOTS",
        "EXCLUDE_EXTRA",
        "EXCLUDE_PATTERNS",
        "INCLUDE_PATTERNS",
        "TOKEN_SAVIOR_MAX_FILE_SIZE",
        "TOKEN_SAVIOR_MAX_FILES",
        "PYTHONPATH",
        "PYTHONHOME",
    ] {
        command.env_remove(name);
    }
    command
        .env("PROJECT_ROOT", project)
        .current_dir(project)
        .stderr(Stdio::from(File::create(iso.root().join(STDERR_LOG))?));
    let started = Instant::now();
    let client = StdioMcp::spawn_server(command)?;
    let mut sampler = Sampler::start(units, client.pid().ok_or("missing server process ID")?);
    let mut session = Session { client };
    session.initialize().await?;
    let request = session.reindex().await?;
    let cold = started.elapsed();
    let peak = sampler
        .finish()
        .map_err(|_| "resource sampler panicked")?
        .peaks
        .tree;
    let warm = session.reindex().await?;
    let overview = session
        .call("list_projects", json!({}), INDEX_DEADLINE)
        .await?;
    let counts = Regex::new(r"(\d+) files, (\d+) functions")?;
    let counts = counts
        .captures(&overview.text)
        .ok_or("missing Token-Savior index counts")?;

    session
        .call(
            "find_symbol",
            json!({"name": symbols[0].name}),
            QUERY_DEADLINE,
        )
        .await?;
    let mut queries = Map::new();
    for query in QUERIES {
        let mut timings = Timings::default();
        for symbol in symbols {
            let answer = session
                .call(query, json!({"name": symbol.name}), QUERY_DEADLINE)
                .await;
            timings.record(
                symbol,
                answer.and_then(|answer| answer.check(Tool::TokenSavior, query, symbol, project)),
            );
        }
        queries.insert(query.into(), timings.summary());
    }
    session.client.close().await;
    Ok(json!({
        "cold_index_seconds": cold.as_secs_f64(),
        "cold_reindex_request_seconds": request.as_secs_f64(),
        "warm_index_seconds": warm.as_secs_f64(),
        "cold_index_peak_memory_bytes": mib_to_bytes(peak),
        "cache_size_bytes": fs::metadata(project.join(".token-savior-cache.json"))?.len(),
        "file_count": counts[1].parse::<u64>()?,
        "function_count": counts[2].parse::<u64>()?,
        "queries": queries,
    }))
}

async fn tokensave(
    binary: &Path,
    project: &Path,
    iso: &IsolatedEnv,
    units: ProcUnits,
    symbols: &[Symbol],
) -> Result<Value> {
    let command = |args: &[&str]| {
        let mut command = Command::new(binary);
        iso.configure_command(&mut command);
        command.current_dir(project).args(args);
        command
    };
    let mut log = tempfile::tempfile()?;
    let mut init = command(&["init", "--no-git-hook", "--cpu-usage", &iso.cpu_usage]);
    init.stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log.try_clone()?);
    let started = Instant::now();
    let (mut child, _group) = process::spawn(init)?;
    let mut sampler = Sampler::start(units, child.id().ok_or("missing init process ID")?);
    let status = tokio::time::timeout(INDEX_DEADLINE, child.wait())
        .await
        .map_err(|_| "init timed out")??;
    let cold = started.elapsed();
    let peak = sampler
        .finish()
        .map_err(|_| "resource sampler panicked")?
        .peaks
        .tree;
    if !status.success() {
        use std::io::{Read, Seek};
        let mut text = String::new();
        log.rewind()?;
        log.read_to_string(&mut text)?;
        return Err(format!("init exited {status}: {}", text.trim()).into());
    }
    let started = Instant::now();
    checked_output(&mut command(&["sync"])).await?;
    let warm = started.elapsed();
    let status: Value =
        serde_json::from_str(&checked_output(&mut command(&["status", "--json"])).await?)?;

    let mut server = Command::new(binary);
    iso.configure_command(&mut server);
    let stderr = File::create(iso.root().join(STDERR_LOG))?;
    server.current_dir(project).stderr(Stdio::from(stderr));
    let mut session = Session {
        client: StdioMcp::spawn(server, project, true)?,
    };
    session.initialize().await?;
    let warmup = json!({"query": symbols[0].name, "limit": 5});
    session
        .call("tokensave_search", warmup, QUERY_DEADLINE)
        .await?;
    let mut queries = Map::new();
    for query in QUERIES {
        let mut timings = Timings::default();
        for symbol in symbols {
            let answer = match query {
                "find_symbol" => {
                    let arguments = json!({"name": symbol.name});
                    session
                        .call("tokensave_find_exact_symbol", arguments, QUERY_DEADLINE)
                        .await
                }
                "get_function_source" => {
                    let arguments = json!({"symbol": symbol.name, "limit": 1});
                    session
                        .call("tokensave_body", arguments, QUERY_DEADLINE)
                        .await
                }
                _ => session.impact(symbol).await,
            };
            timings.record(
                symbol,
                answer.and_then(|answer| answer.check(Tool::TokenSave, query, symbol, project)),
            );
        }
        queries.insert(query.into(), timings.summary());
    }
    session.client.close().await;
    Ok(json!({
        "cold_index_seconds": cold.as_secs_f64(),
        "warm_index_seconds": warm.as_secs_f64(),
        "cold_index_peak_memory_bytes": mib_to_bytes(peak),
        "cache_size_bytes": fs::metadata(graph::database(project)?)?.len(),
        "file_count": status["file_count"],
        "node_count": status["node_count"],
        "edge_count": status["edge_count"],
        "files_by_language": status["files_by_language"],
        "queries": queries,
    }))
}

fn mib_to_bytes(mib: f64) -> u64 {
    (mib * 1048576.0) as u64
}

struct Session {
    client: StdioMcp,
}

struct Answer {
    text: String,
    roundtrip: Duration,
    handler_ms: Option<f64>,
}

impl Session {
    async fn initialize(&mut self) -> Result<()> {
        self.client
            .initialize(
                "2025-03-26",
                "tokensave-bench",
                env!("CARGO_PKG_VERSION"),
                INITIALIZE_DEADLINE,
            )
            .await?;
        Ok(())
    }

    async fn call(&mut self, tool: &str, arguments: Value, deadline: Duration) -> Result<Answer> {
        let started = Instant::now();
        let params = json!({"name": tool, "arguments": arguments});
        let response = self
            .client
            .request_with_timeout("tools/call", params, deadline)
            .await?;
        let roundtrip = started.elapsed();
        if let Some(error) = response_error(&response) {
            return Err(format!("{tool}: {error}").into());
        }
        let result = &response["result"];
        let blocks = result["content"].as_array().into_iter().flatten();
        let text: Vec<_> = blocks.filter_map(|block| block["text"].as_str()).collect();
        let text = text.join("\n");
        if let Some(error) = text_error(&text) {
            return Err(format!("{tool}: {error}").into());
        }
        Ok(Answer {
            text,
            roundtrip,
            handler_ms: result["_meta"]["duration_us"]
                .as_f64()
                .map(|us| us / 1000.0),
        })
    }

    async fn reindex(&mut self) -> Result<Duration> {
        let answer = self.call("reindex", json!({}), INDEX_DEADLINE).await?;
        if !answer.text.ends_with("re-indexed successfully.") {
            return Err(format!("unexpected reindex answer: {}", answer.text).into());
        }
        Ok(answer.roundtrip)
    }

    /// TokenSave resolves the name to a node ID before it can query the impact.
    async fn impact(&mut self, symbol: &Symbol) -> Result<Answer> {
        let arguments = json!({"query": symbol.name, "limit": 1, "format": "json", "ids": true});
        let search = self
            .call("tokensave_search", arguments, QUERY_DEADLINE)
            .await?;
        let nodes: Value = serde_json::from_str(&search.text)?;
        let node = &nodes[0];
        if node["name"] != symbol.name.as_str() || node["file"] != symbol.file.as_str() {
            return Err(format!("search returned {node} first").into());
        }
        let arguments = json!({"node_id": node["id"], "max_depth": 3});
        let impact = self
            .call("tokensave_impact", arguments, QUERY_DEADLINE)
            .await?;
        Ok(Answer {
            text: impact.text,
            roundtrip: search.roundtrip + impact.roundtrip,
            handler_ms: search
                .handler_ms
                .zip(impact.handler_ms)
                .map(|(search, impact)| search + impact),
        })
    }
}

impl Answer {
    fn check(self, tool: Tool, query: &str, symbol: &Symbol, project: &Path) -> Result<Self> {
        let correct = match query {
            "find_symbol" => symbol.is_located_in(tool, &self.text),
            "get_function_source" => symbol.has_source(tool, &self.text, project)?,
            _ => symbol.has_impact(tool, &self.text, project)?,
        };
        if !correct {
            let text: String = self.text.chars().take(200).collect();
            return Err(format!(
                "answer is empty or not about {} in {}: {text}",
                symbol.name, symbol.file
            )
            .into());
        }
        Ok(self)
    }
}

impl Symbol {
    /// Whether a JSON row has exactly this name and file.
    fn matches(&self, row: &Value) -> bool {
        row["name"] == self.name.as_str() && row["file"] == self.file.as_str()
    }

    fn is_located_in(&self, tool: Tool, text: &str) -> bool {
        let Ok(answer) = serde_json::from_str::<Value>(text) else {
            return false;
        };
        match tool {
            Tool::TokenSavior => self.matches(&answer),
            Tool::TokenSave => array(&answer["matches"]).any(|row| self.matches(row)),
        }
    }

    /// Checks that the answer is this function's source text from its file.
    /// Only TokenSave names the file, so the text is compared with it.
    fn has_source(&self, tool: Tool, text: &str, project: &Path) -> Result<bool> {
        let source = match tool {
            Tool::TokenSavior => text,
            Tool::TokenSave => {
                let header = format!(
                    r"(?m)^file: {}:\d+-\d+: {} \(\w+\)\n",
                    regex::escape(&self.file),
                    regex::escape(&self.name)
                );
                let Some(header) = Regex::new(&header)?.find(text) else {
                    return Ok(false);
                };
                &text[header.end()..]
            }
        };
        let definition = format!(
            r"(?m)^(?:async[ \t]+)?def[ \t]+{}\b",
            regex::escape(&self.name)
        );
        let file = fs::read(project.join(&self.file))?;
        Ok(Regex::new(&definition)?.is_match(source)
            && String::from_utf8_lossy(&file).contains(source.trim()))
    }

    /// Checks that the answer lists dependents of this function. TokenSave puts
    /// the function itself in the list. Token-Savior does not name it at all, so
    /// the source of every direct dependent must mention it.
    fn has_impact(&self, tool: Tool, text: &str, project: &Path) -> Result<bool> {
        let Ok(answer) = serde_json::from_str::<Value>(text) else {
            return Ok(false);
        };
        if let Tool::TokenSave = tool {
            let mut nodes = array(&answer["nodes"]);
            let others = nodes.clone().any(|row| !self.matches(row));
            return Ok(others && nodes.any(|row| self.matches(row)));
        }
        let word = Regex::new(&format!(r"\b{}\b", regex::escape(&self.name)))?;
        let mut mentioned = false;
        for row in array(&answer["direct"]) {
            mentioned = mentions(row, &word, project);
            if !mentioned {
                break;
            }
        }
        Ok(mentioned)
    }
}

fn array(value: &Value) -> std::slice::Iter<'_, Value> {
    value
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
}

/// Whether the source lines of a Token-Savior dependent contain the word.
fn mentions(row: &Value, word: &Regex, project: &Path) -> bool {
    let line = |key: &str| usize::try_from(row[key].as_u64()?).ok();
    let (Some(file), Some(first), Some(last)) =
        (row["file"].as_str(), line("line"), line("end_line"))
    else {
        return false;
    };
    let Ok(source) = fs::read(project.join(file)) else {
        return false;
    };
    let source = String::from_utf8_lossy(&source);
    let count = (last + 1).saturating_sub(first);
    let mut lines = source.lines().skip(first.saturating_sub(1)).take(count);
    lines.any(|line| word.is_match(line))
}

/// Token-Savior reports failures as text without setting `isError`.
fn text_error(text: &str) -> Option<String> {
    if text.starts_with("Error:") {
        return Some(text.into());
    }
    let value: Value = serde_json::from_str(text).ok()?;
    let error = value.get("error").or_else(|| value.get(0)?.get("error"))?;
    (!error.is_null()).then(|| error.to_string())
}

#[derive(Default)]
struct Timings {
    roundtrip_ms: Vec<f64>,
    handler_ms: Vec<f64>,
    errors: Vec<String>,
}

impl Timings {
    fn record(&mut self, symbol: &Symbol, answer: Result<Answer>) {
        match answer {
            Ok(answer) => {
                self.roundtrip_ms.push(milliseconds(answer.roundtrip));
                self.handler_ms.extend(answer.handler_ms);
            }
            Err(error) => self.errors.push(format!("{}: {error}", symbol.name)),
        }
    }

    fn summary(&self) -> Value {
        let mean = |values: &[f64]| {
            (!values.is_empty()).then(|| values.iter().sum::<f64>() / values.len() as f64)
        };
        json!({
            "samples": self.roundtrip_ms.len(),
            "roundtrip_avg_ms": mean(&self.roundtrip_ms),
            "roundtrip_median_ms": median(&self.roundtrip_ms),
            "handler_avg_ms": mean(&self.handler_ms),
            "errors": self.errors,
        })
    }
}

const METRICS: [&str; 6] = [
    "cold_index_seconds",
    "warm_index_seconds",
    "cold_index_peak_memory_bytes",
    "cache_size_bytes",
    "file_count",
    "node_count",
];

/// Median of each metric over the trials that completed.
fn medians(trials: &[Value]) -> Value {
    let over = |pointer: &str| {
        let values: Vec<_> = trials
            .iter()
            .filter_map(|trial| trial.pointer(pointer)?.as_f64())
            .collect();
        median(&values)
    };
    let mut result = Map::new();
    for metric in METRICS {
        result.insert(metric.into(), json!(over(&format!("/{metric}"))));
    }
    result.insert("function_count".into(), json!(over("/function_count")));
    for query in QUERIES {
        for metric in ["roundtrip_avg_ms", "roundtrip_median_ms", "handler_avg_ms"] {
            let value = over(&format!("/queries/{query}/{metric}"));
            result.insert(format!("{query}_{metric}"), json!(value));
        }
    }
    Value::Object(result)
}

fn render(report: &Value) -> String {
    let mut lines = vec!["# TokenSave vs Token-Savior".to_owned(), String::new()];
    lines.extend(DISCLOSURES.map(|text| format!("- {text}")));
    lines.push(format!(
        "- Values are medians of {} trials.",
        report["repeats"]
    ));
    for result in report["results"].as_array().into_iter().flatten() {
        let name = result["repo"].as_str().unwrap_or_default();
        lines.extend([
            String::new(),
            format!(
                "## {name} {} (`{}`)",
                text(&result["ref"]),
                text(&result["commit"])
            ),
            String::new(),
            format!(
                "Python source: {}",
                bytes(&report["naive_source_size_bytes"][name])
            ),
            String::new(),
            "| Metric | Token-Savior | TokenSave | TokenSave handler |".into(),
            "| --- | ---: | ---: | ---: |".into(),
        ]);
        let (savior, save) = (
            &result["token_savior"]["median"],
            &result["tokensave"]["median"],
        );
        let mut row = |label: &str, savior: String, save: String, handler: String| {
            lines.push(format!("| {label} | {savior} | {save} | {handler} |"));
        };
        let none = || "-".to_owned();
        for (label, key) in [
            ("Cold index", "cold_index_seconds"),
            ("Warm reindex", "warm_index_seconds"),
        ] {
            row(
                label,
                number(&savior[key], 3, " s"),
                number(&save[key], 3, " s"),
                none(),
            );
        }
        for (label, key) in [
            ("Peak memory", "cold_index_peak_memory_bytes"),
            ("Index size", "cache_size_bytes"),
        ] {
            row(label, bytes(&savior[key]), bytes(&save[key]), none());
        }
        row(
            "Files indexed",
            number(&savior["file_count"], 0, ""),
            number(&save["file_count"], 0, ""),
            none(),
        );
        row(
            "Functions / graph nodes",
            number(&savior["function_count"], 0, ""),
            number(&save["node_count"], 0, ""),
            none(),
        );
        for query in QUERIES {
            for statistic in ["avg", "median"] {
                let key = format!("{query}_roundtrip_{statistic}_ms");
                let handler = match statistic {
                    "avg" => number(&save[format!("{query}_handler_avg_ms")], 3, " ms"),
                    _ => none(),
                };
                row(
                    &format!("`{query}` {statistic}"),
                    number(&savior[&key], 3, " ms"),
                    number(&save[&key], 3, " ms"),
                    handler,
                );
            }
        }
        for tool in ["token_savior", "tokensave"] {
            for trial in result[tool]["trials"].as_array().into_iter().flatten() {
                if let Some(error) = trial["error"].as_str() {
                    let stderr = trial["server_stderr"]
                        .as_str()
                        .unwrap_or("no server output");
                    lines.push(format!("\n{tool} trial failed: `{error}` (`{stderr}`)"));
                }
            }
            for query in QUERIES {
                let path = format!("/queries/{query}/errors");
                let trials = result[tool]["trials"].as_array().into_iter().flatten();
                let errors: usize = trials
                    .filter_map(|trial| Some(trial.pointer(&path)?.as_array()?.len()))
                    .sum();
                if errors > 0 {
                    lines.push(format!(
                        "\n{tool} `{query}`: {errors} answers excluded, see `errors` in the JSON."
                    ));
                }
            }
        }
    }
    lines.join("\n") + "\n"
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn number(value: &Value, digits: usize, unit: &str) -> String {
    value
        .as_f64()
        .map_or_else(|| "N/A".into(), |value| format!("{value:.digits$}{unit}"))
}

fn bytes(value: &Value) -> String {
    value.as_f64().map_or_else(
        || "N/A".into(),
        |value| format!("{:.1} MiB", value / 1048576.0),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_errors_are_failures() {
        for text in [
            "Error: function 'x' not found",
            r#"{"error":"symbol 'x' not found"}"#,
            r#"[{"error":"'x' not found in dependency graph"}]"#,
        ] {
            assert!(text_error(text).is_some(), "{text}");
        }
        for text in [
            "def error(): pass",
            r#"{"name":"error"}"#,
            r#"[{"name":"x"}]"#,
            "[]",
        ] {
            assert_eq!(text_error(text), None, "{text}");
        }
    }

    #[test]
    fn samples_only_functions_defined_once_and_used() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        fs::write(
            scratch.path().join("a.py"),
            "def used(): pass\ndef unused(): pass\ndef twice(): pass\nclass Kind: pass\n",
        )?;
        fs::write(
            scratch.path().join("b.py"),
            "used()\nKind()\ntwice()\ndef twice(): pass\nclass Other:\n    def method(self): self.method()\n",
        )?;
        let (_, symbols) = sample_symbols(scratch.path(), 42)?;
        let found: Vec<_> = symbols
            .iter()
            .map(|s| (s.name.as_str(), s.file.as_str()))
            .collect();
        assert_eq!(found, [("used", "a.py")]);
        Ok(())
    }

    const FILE: &str = "pkg/a.py";

    fn symbol() -> Symbol {
        Symbol {
            name: "load".into(),
            file: FILE.into(),
        }
    }

    fn project() -> Result<tempfile::TempDir> {
        let project = tempfile::tempdir()?;
        fs::create_dir(project.path().join("pkg"))?;
        fs::write(
            project.path().join(FILE),
            "@cached\ndef load(x):\n    return x\n\n\ndef load_all():\n    return 1\n",
        )?;
        fs::write(
            project.path().join("b.py"),
            "def caller():\n    return load(1)\n\n\ndef other():\n    return load_all()\n",
        )?;
        fs::write(project.path().join("c.py"), "def load(x):\n    return -x\n")?;
        Ok(project)
    }

    /// Records the answers and returns how many were timed.
    fn timed(tool: Tool, query: &str, answers: &[&str]) -> Result<usize> {
        let (symbol, project) = (symbol(), project()?);
        let mut timings = Timings::default();
        for text in answers {
            let answer = Answer {
                text: (*text).into(),
                roundtrip: Duration::from_millis(4),
                handler_ms: None,
            };
            timings.record(&symbol, answer.check(tool, query, &symbol, project.path()));
        }
        assert_eq!(
            timings.errors.len() + timings.roundtrip_ms.len(),
            answers.len()
        );
        Ok(timings.roundtrip_ms.len())
    }

    #[test]
    fn failed_calls_are_not_timed() {
        let mut timings = Timings::default();
        timings.record(&symbol(), Err("timed out".into()));
        let summary = timings.summary();
        assert_eq!(summary["samples"], 0);
        assert_eq!(summary["roundtrip_avg_ms"], Value::Null);
        assert_eq!(summary["errors"], json!(["load: timed out"]));
    }

    #[test]
    fn locations_need_the_symbol_and_its_file() -> Result<()> {
        let savior = |name: &str, file: &str| json!({"name": name, "file": file}).to_string();
        let save = |name: &str, file: &str| {
            json!({"count": 1, "matches": [{"name": name, "file": file}]}).to_string()
        };
        let none = json!({"count": 0, "matches": []}).to_string();
        for (tool, right, wrong) in [
            (
                Tool::TokenSavior,
                savior("load", FILE),
                [
                    savior("load_all", FILE),
                    savior("load", "c.py"),
                    "[]".into(),
                ],
            ),
            (
                Tool::TokenSave,
                save("load", FILE),
                [save("load_all", FILE), save("load", "c.py"), none],
            ),
        ] {
            assert_eq!(timed(tool, "find_symbol", &[&right])?, 1);
            for answer in &wrong {
                assert_eq!(timed(tool, "find_symbol", &[answer])?, 0, "timed {answer}");
            }
        }
        Ok(())
    }

    #[test]
    fn sources_need_the_symbol_and_its_file() -> Result<()> {
        let query = "get_function_source";
        let savior = "@cached\ndef load(x):\n    return x";
        assert_eq!(timed(Tool::TokenSavior, query, &[savior])?, 1);
        for answer in [
            "def load_all():\n    return 1",
            "def load(x):\n    return -x",
            "",
        ] {
            assert_eq!(
                timed(Tool::TokenSavior, query, &[answer])?,
                0,
                "timed {answer}"
            );
        }

        let save = |file: &str, name: &str, body: &str| {
            format!("match_count: 1\n\nfile: {file}:2-3: {name} (function)\n{body}\n\n")
        };
        let right = save(FILE, "load", "def load(x):\n    return x");
        assert_eq!(timed(Tool::TokenSave, query, &[&right])?, 1);
        for answer in [
            save(FILE, "load_all", "def load_all():\n    return 1"),
            save("c.py", "load", "def load(x):\n    return -x"),
            save(FILE, "load", "def load(x):\n    return -x"),
            "No symbol named 'load' found.".into(),
        ] {
            assert_eq!(
                timed(Tool::TokenSave, query, &[&answer])?,
                0,
                "timed {answer}"
            );
        }
        Ok(())
    }

    #[test]
    fn impacts_need_dependents_of_the_symbol() -> Result<()> {
        let query = "get_change_impact";
        let caller = json!({"name": "caller", "file": "b.py", "line": 1, "end_line": 2});
        // It uses `load_all`, which only starts with the expected name.
        let other = json!({"name": "other", "file": "b.py", "line": 5, "end_line": 6});
        let savior = |direct: &[&Value]| json!({"direct": direct, "transitive": []}).to_string();
        assert_eq!(timed(Tool::TokenSavior, query, &[&savior(&[&caller])])?, 1);
        for answer in [
            savior(&[&other]),
            savior(&[&caller, &other]),
            savior(&[]),
            "[]".into(),
        ] {
            assert_eq!(
                timed(Tool::TokenSavior, query, &[&answer])?,
                0,
                "timed {answer}"
            );
        }

        let this = json!({"name": "load", "file": FILE});
        let namesake = json!({"name": "load", "file": "c.py"});
        let save = |nodes: &[&Value]| json!({"nodes": nodes}).to_string();
        assert_eq!(
            timed(Tool::TokenSave, query, &[&save(&[&this, &caller])])?,
            1
        );
        for answer in [
            save(&[&namesake, &caller]),
            save(&[&this]),
            save(&[]),
            "[]".into(),
        ] {
            assert_eq!(
                timed(Tool::TokenSave, query, &[&answer])?,
                0,
                "timed {answer}"
            );
        }
        Ok(())
    }
}
