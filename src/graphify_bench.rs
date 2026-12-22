//! Compatibility and coexistence checks with a prepared Graphify installation.
//!
//! Both commands work on synthetic repositories in a disposable directory. They
//! never call a model, install hooks or read either tool's database.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use clap::Args;
use serde_json::{json, Value};

use crate::isolation::IsolatedEnv;
use crate::manifest::{file_sha256, BuildInfo, HardwareInfo};
use crate::mcp_footprint::{checked_output, isolated_git};
use crate::stats;
use crate::stdio_mcp::ProcessGroup;
use crate::token_savior::read_metadata;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const GRAPHIFY_COMMIT: &str = "0a8cd4e1e342235fe53e881fb5d591bf0460071f";
const GRAPHIFY_VERSION: &str = "0.9.97";
const GNU_TIME: &str = "/usr/bin/time";
const MAX_OUTPUT_BYTES: u64 = 1024 * 1024;
const MAX_CORPUS_FILES: usize = 5000;
const MAX_CORPUS_BYTES: u64 = 64 * 1024 * 1024;
const NOOP_RUNS: usize = 3;

const PACKAGE_SCRIPT: &str = "import platform; from importlib.metadata import version; import graphify; print(version('graphifyy')); print(graphify.__file__); print(platform.python_version())";
const DEPENDENCIES_SCRIPT: &str = "import json; from importlib.metadata import distributions; print(json.dumps({d.metadata['Name']: d.version for d in distributions()}))";
/// Graphify's own validator and the NetworkX reader it uses.
const LOAD_SCRIPT: &str = "import json,sys; from graphify.validate import assert_valid; from networkx.readwrite.json_graph import node_link_graph; d=json.load(open(sys.argv[1])); assert_valid(d); g=node_link_graph(d, edges='links'); assert g.is_directed() and g.is_multigraph(); assert g.number_of_edges()==len(d['links'])";

#[derive(Args)]
pub struct GraphifyCompatArgs {
    /// TokenSave CLI to check.
    #[arg(long, alias = "tokensave")]
    external_bin: PathBuf,
    /// JSON with build_features, db_backend, extraction_mode, lock_sha256 and
    /// rustc for the TokenSave CLI.
    #[arg(long)]
    build_metadata: PathBuf,
    /// Python interpreter with the pinned editable Graphify checkout.
    #[arg(long)]
    graphify_python: PathBuf,
    #[arg(long)]
    graphify_source: PathBuf,
    /// Report path. It must not exist yet.
    #[arg(long)]
    output: PathBuf,
    /// Repeated exports, which must be byte-identical.
    #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u32).range(2..=100))]
    runs: u32,
}

#[derive(Args)]
pub struct GraphifyCoexistenceArgs {
    /// TokenSave CLI to measure.
    #[arg(long, alias = "tokensave")]
    external_bin: PathBuf,
    /// JSON with build_features, db_backend, extraction_mode, lock_sha256 and
    /// rustc for the TokenSave CLI.
    #[arg(long)]
    build_metadata: PathBuf,
    /// Pinned Graphify CLI.
    #[arg(long)]
    graphify: PathBuf,
    /// Report path. It must not exist yet.
    #[arg(long)]
    output: PathBuf,
    /// Also index a copy of this repository's tracked .rs and .py files.
    #[arg(long)]
    benchmark_repo: Option<PathBuf>,
}

pub async fn run_compat(args: GraphifyCompatArgs) -> std::result::Result<(), String> {
    compat(args).await.map_err(|error| error.to_string())
}

pub async fn run_coexistence(args: GraphifyCoexistenceArgs) -> std::result::Result<(), String> {
    coexistence(args).await.map_err(|error| error.to_string())
}

#[derive(Clone, Copy, PartialEq)]
enum Expect {
    Success,
    Refusal,
}

struct Step {
    name: String,
    seconds: f64,
    exit_code: i32,
    /// CPU seconds and peak RSS in KiB, when GNU time is used.
    usage: Option<(f64, u64)>,
}

/// Runs and records commands in one isolated environment.
struct Steps<'a> {
    iso: &'a IsolatedEnv,
    deadline: Duration,
    measure_usage: bool,
    done: Vec<Step>,
}

impl Steps<'_> {
    async fn run(&mut self, name: &str, cwd: &Path, command: &[&str]) -> Result<String> {
        self.run_expecting(Expect::Success, name, cwd, command)
            .await
    }

    async fn run_expecting(
        &mut self,
        expect: Expect,
        name: &str,
        cwd: &Path,
        arguments: &[&str],
    ) -> Result<String> {
        let usage_file = self.iso.root().join("usage");
        let mut words = arguments.iter();
        let mut command = if self.measure_usage {
            // Its own small process keeps this runner's memory out of the peak.
            let mut command = Command::new(GNU_TIME);
            command.args(["-f", "%U %S %M", "-o"]).arg(&usage_file);
            command
        } else {
            Command::new(words.next().ok_or("empty command")?)
        };
        command.args(words);
        self.iso.configure_command(&mut command);
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("GIT_") {
                command.env_remove(key);
            }
        }
        // Files keep output of any size out of memory.
        let (stdout, stderr) = (
            self.iso.root().join("step.stdout"),
            self.iso.root().join("step.stderr"),
        );
        command
            .current_dir(cwd)
            .env("GRAPHIFY_BACKEND", "none")
            .env("GRAPHIFY_QUERY_LOG_DISABLE", "1")
            .env("GRAPHIFY_NO_TIPS", "1")
            .stdin(Stdio::null())
            .stdout(File::create(&stdout)?)
            .stderr(File::create(&stderr)?);
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);

        let started = Instant::now();
        let mut child = tokio::process::Command::from(command)
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| format!("{name}: {error}"))?;
        // Dropping the group kills whatever the command leaves running.
        let _group = ProcessGroup::new(child.id());
        let status = tokio::time::timeout(self.deadline, child.wait())
            .await
            .map_err(|_| format!("{name}: timed out"))??;
        let seconds = started.elapsed().as_secs_f64();

        let output = read_capped(&stdout).map_err(|error| format!("{name}: {error}"))?;
        let errors = read_capped(&stderr).map_err(|error| format!("{name}: {error}"))?;
        let exit_code = status
            .code()
            .ok_or_else(|| format!("{name}: killed by a signal"))?;
        if (expect == Expect::Success) != status.success() {
            let detail = errors.trim();
            return Err(format!("{name}: unexpected exit {exit_code}: {detail}").into());
        }
        let usage = if self.measure_usage {
            Some(
                parse_usage(&fs::read_to_string(&usage_file)?)
                    .ok_or("unreadable GNU time output")?,
            )
        } else {
            None
        };
        self.done.push(Step {
            name: name.into(),
            seconds,
            exit_code,
            usage,
        });
        Ok(output)
    }
}

fn read_capped(path: &Path) -> Result<String> {
    let mut bytes = Vec::new();
    let size = File::open(path)?
        .take(MAX_OUTPUT_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if size as u64 > MAX_OUTPUT_BYTES {
        return Err("output exceeds 1 MiB".into());
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Parses "user system peak-kib". A diagnostic precedes it on a nonzero exit.
fn parse_usage(text: &str) -> Option<(f64, u64)> {
    let mut fields = text.lines().last()?.split_whitespace();
    let user: f64 = fields.next()?.parse().ok()?;
    let system: f64 = fields.next()?.parse().ok()?;
    Some((user + system, fields.next()?.parse().ok()?))
}

fn require(condition: bool, message: &str) -> Result<()> {
    if condition {
        Ok(())
    } else {
        Err(format!("check failed: {message}").into())
    }
}

fn text(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| format!("{} is not UTF-8", path.display()).into())
}

fn read_json(path: &Path) -> Result<Value> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

fn array<'a>(value: &'a Value, key: &str) -> Result<&'a [Value]> {
    let items = value[key]
        .as_array()
        .ok_or_else(|| format!("graph has no {key}"))?;
    Ok(items)
}

fn endpoints_exist(nodes: &[Value], edges: &[Value]) -> bool {
    let ids: BTreeSet<_> = nodes
        .iter()
        .filter_map(|node| node["id"].as_str())
        .collect();
    let known = |id: &Value| id.as_str().is_some_and(|id| ids.contains(id));
    ids.len() == nodes.len()
        && edges
            .iter()
            .all(|edge| known(&edge["source"]) && known(&edge["target"]))
}

/// Fails before any work when the report exists, and never overwrites one.
fn check_unused(output: &Path) -> Result<()> {
    require(
        !output.exists(),
        "the output exists; choose a new report path",
    )
}

fn write_report(output: &Path, report: &Value) -> Result<()> {
    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = File::create_new(output)?;
    writeln!(file, "{}", serde_json::to_string_pretty(report)?)?;
    Ok(())
}

/// Checks an export of the fixture against the TokenSave producer contract.
fn check_export(graph: &Value) -> Result<()> {
    let meta = &graph["graph"];
    require(meta["schema_version"] == 1, "supported Graphify schema")?;
    require(
        meta["tokensave_interchange_version"] == 1
            && meta["target_graphify_commit"] == GRAPHIFY_COMMIT,
        "supported producer contract",
    )?;
    require(
        graph["directed"] == true && graph["multigraph"] == true && meta["truncated"] == false,
        "complete directed multigraph",
    )?;
    let (nodes, edges) = (array(graph, "nodes")?, array(graph, "links")?);
    require(
        !nodes.is_empty() && endpoints_exist(nodes, edges),
        "unique nodes and known endpoints",
    )?;
    for node in nodes {
        let location = node["source_location"].as_str().unwrap_or_default();
        require(
            node["source_file"] == "core.rs" && location.starts_with('L'),
            "source location",
        )?;
        let leaks = ["signature", "docstring", "body"]
            .iter()
            .any(|key| node.get(key).is_some());
        require(!leaks, "no source text in nodes")?;
    }
    for edge in edges {
        require(
            edge["confidence"].is_string() && edge["confidence"] != "EXTRACTED",
            "TokenSave edges are not labelled as extracted by Graphify",
        )?;
        require(
            edge.get("tokensave_resolved_by").is_some(),
            "edge provenance",
        )?;
    }
    require(
        edges.iter().any(|edge| edge["relation"] == "calls"),
        "a call edge",
    )
}

fn symbol_id<'a>(graph: &'a Value, symbol: &str) -> Result<&'a str> {
    let matches = |node: &&Value| {
        node["label"]
            .as_str()
            .and_then(|label| label.rsplit("::").next())
            == Some(symbol)
    };
    let node = array(graph, "nodes")?.iter().find(matches);
    node.and_then(|node| node["id"].as_str())
        .ok_or_else(|| format!("{symbol} is not in the export").into())
}

async fn compat(args: GraphifyCompatArgs) -> Result<()> {
    check_unused(&args.output)?;
    let metadata = read_metadata(&args.build_metadata)?;
    let binary = args.external_bin.canonicalize()?;
    let tokensave = text(&binary)?;
    // Resolving the interpreter's symlink would leave its virtual environment.
    let python = std::path::absolute(&args.graphify_python)?;
    let python = text(&python)?;
    let upstream = args.graphify_source.canonicalize()?;
    let iso = IsolatedEnv::new("balanced")?;
    let base = iso.root().canonicalize()?.join("work");
    let (repo, render) = (base.join("repo"), base.join("render"));
    fs::create_dir_all(&repo)?;
    fs::create_dir(&render)?;
    let project = text(&repo)?;
    let mut steps = Steps {
        iso: &iso,
        deadline: Duration::from_secs(60),
        measure_usage: false,
        done: vec![],
    };

    let commit = ["git", "-C", text(&upstream)?, "rev-parse", "HEAD"];
    let commit = steps.run("graphify_commit", &repo, &commit).await?;
    require(
        commit.trim() == GRAPHIFY_COMMIT,
        "Graphify checkout is at the pinned commit",
    )?;
    let status = [
        "git",
        "-C",
        text(&upstream)?,
        "status",
        "--porcelain",
        "--untracked-files=no",
    ];
    let status = steps.run("graphify_clean", &repo, &status).await?;
    require(
        status.trim().is_empty(),
        "Graphify checkout has no tracked changes",
    )?;
    let package = steps
        .run("graphify_package", &repo, &[python, "-c", PACKAGE_SCRIPT])
        .await?;
    let package: Vec<_> = package.lines().collect();
    let [version, module, python_version] = package[..] else {
        return Err("unexpected Graphify package output".into());
    };
    require(
        version == GRAPHIFY_VERSION && Path::new(module).canonicalize()?.starts_with(&upstream),
        "Graphify Python imports the pinned editable checkout",
    )?;
    let dependencies = steps
        .run(
            "graphify_dependencies",
            &repo,
            &[python, "-c", DEPENDENCIES_SCRIPT],
        )
        .await?;
    let dependencies: Value = serde_json::from_str(&dependencies)?;
    let binary_version = steps
        .run("tokensave_version", &repo, &[tokensave, "--version"])
        .await?;

    let source = repo.join("core.rs");
    let identity = [
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.invalid",
    ];
    let git = |arguments: &[&'static str]| -> Vec<&str> {
        [
            &["git", "-c", "core.hooksPath=/dev/null"],
            &identity[..],
            arguments,
        ]
        .concat()
    };
    steps
        .run("git_init", &repo, &git(&["init", "-b", "main"]))
        .await?;
    steps
        .run(
            "git_commit",
            &repo,
            &git(&["commit", "--allow-empty", "-m", "fixture"]),
        )
        .await?;
    fs::write(
        &source,
        "pub fn alpha() -> i32 { beta() }\nfn beta() -> i32 { 7 }\n",
    )?;
    steps
        .run("git_add", &repo, &git(&["add", "core.rs"]))
        .await?;
    steps
        .run(
            "git_source_commit",
            &repo,
            &git(&["commit", "-m", "source fixture"]),
        )
        .await?;
    let init = [
        tokensave,
        "init",
        project,
        "--no-git-hook",
        "--cpu-usage",
        "balanced",
    ];
    steps.run("tokensave_init", &repo, &init).await?;

    let mut snapshots = Vec::new();
    for index in 0..args.runs {
        let snapshot = base.join(format!("snapshot-{index}.json"));
        let path = text(&snapshot)?;
        steps
            .run("export", &repo, &export(tokensave, project, path))
            .await?;
        let graph = read_json(&snapshot)?;
        check_export(&graph)?;
        steps
            .run("graphify_load", &repo, &[python, "-c", LOAD_SCRIPT, path])
            .await?;
        let (alpha, beta) = (symbol_id(&graph, "alpha")?, symbol_id(&graph, "beta")?);
        let graphify = [python, "-m", "graphify"];
        let explain = [&graphify[..], &["explain", alpha, "--graph", path]].concat();
        let answer = steps.run("graphify_explain", &repo, &explain).await?;
        require(answer.contains("alpha"), "Graphify explains alpha")?;
        let query = [&graphify[..], &["query", "alpha", "--graph", path]].concat();
        let answer = steps.run("graphify_query", &repo, &query).await?;
        require(answer.contains("alpha"), "Graphify finds alpha")?;
        let path = [
            &graphify[..],
            &["path", alpha, beta, "--directed", "--graph", path],
        ]
        .concat();
        let answer = steps.run("graphify_path", &repo, &path).await?;
        require(
            answer.contains("alpha") && answer.contains("beta"),
            "path from alpha to beta",
        )?;
        snapshots.push(snapshot);
    }
    let first = snapshots.first().ok_or("no snapshots")?;
    let bytes = fs::read(first)?;
    for snapshot in &snapshots {
        require(
            fs::read(snapshot)? == bytes,
            "repeated exports are byte-identical",
        )?;
    }
    let graph: Value = serde_json::from_slice(&bytes)?;

    // Existing output, exceeded budget, then an index older than its source.
    let refusal = "export_refusal";
    let existing = export(tokensave, project, text(first)?);
    steps
        .run_expecting(Expect::Refusal, refusal, &repo, &existing)
        .await?;
    require(
        fs::read(first)? == bytes,
        "a refused export keeps the existing file",
    )?;
    let rejected = base.join("rejected.json");
    let mut over_budget = export(tokensave, project, text(&rejected)?);
    let stale = over_budget.clone();
    over_budget.extend(["--max-nodes", "1"]);
    steps
        .run_expecting(Expect::Refusal, refusal, &repo, &over_budget)
        .await?;
    require(!rejected.exists(), "an export over budget writes nothing")?;
    let changed = "pub fn changed() {}\n";
    fs::write(&source, changed)?;
    steps
        .run_expecting(Expect::Refusal, refusal, &repo, &stale)
        .await?;
    require(
        !rejected.exists(),
        "an export of a stale index writes nothing",
    )?;

    steps
        .run("tokensave_sync", &repo, &[tokensave, "sync", project])
        .await?;
    let updated = base.join("updated.json");
    steps
        .run(
            "export",
            &repo,
            &export(tokensave, project, text(&updated)?),
        )
        .await?;
    let updated_graph = read_json(&updated)?;
    let generation = |graph: &Value| graph["graph"]["generation"].clone();
    require(
        !generation(&updated_graph).is_null() && generation(&updated_graph) != generation(&graph),
        "a sync changes the generation",
    )?;
    let updated = fs::read_to_string(&updated)?;
    require(
        !updated.contains("alpha"),
        "the new export has no removed symbols",
    )?;

    // Linked worktrees with conflicting uncommitted content use separate indexes.
    let other = base.join("worktree");
    let worktree = text(&other)?;
    let add = [
        "git",
        "-c",
        "core.hooksPath=/dev/null",
        "worktree",
        "add",
        "-b",
        "other",
        worktree,
    ];
    steps.run("worktree_add", &repo, &add).await?;
    fs::write(other.join("core.rs"), "pub fn other_dirty_view() {}\n")?;
    let init = [
        tokensave,
        "init",
        worktree,
        "--no-git-hook",
        "--cpu-usage",
        "balanced",
    ];
    steps.run("worktree_init", &other, &init).await?;
    let track = [tokensave, "branch", "add", "other", "--path", worktree];
    steps.run("worktree_track", &other, &track).await?;
    let other_export = base.join("other.json");
    let command = export(tokensave, worktree, text(&other_export)?);
    steps.run("worktree_export", &other, &command).await?;
    require(
        generation(&read_json(&other_export)?) != generation(&updated_graph),
        "worktrees have different generations",
    )?;
    require(
        fs::read_to_string(&other_export)?.contains("other_dirty_view")
            && !updated.contains("other_dirty_view")
            && fs::read_to_string(&source)? == changed,
        "worktrees do not see each other's changes",
    )?;

    let html = [
        "-m",
        "graphify",
        "export",
        "html",
        "--node-limit",
        "1000",
        "--graph",
    ];
    let html = [&[python], &html[..], &[text(first)?]].concat();
    steps.run("graphify_html", &render, &html).await?;
    let mut pages = 0;
    for entry in fs::read_dir(&base)? {
        let path = entry?.path();
        if path
            .extension()
            .is_some_and(|extension| extension == "html")
        {
            require(path.metadata()?.len() > 0, "HTML pages have content")?;
            pages += 1;
        }
    }
    require(pages > 0, "Graphify wrote an HTML page")?;

    let samples: Vec<_> = steps
        .done
        .iter()
        .map(|step| {
            json!({"phase": step.name, "seconds": step.seconds, "exit_code": step.exit_code})
        })
        .collect();
    let report = json!({
        "kind": "fixture_compatibility_smoke",
        "graphify_commit": GRAPHIFY_COMMIT, "graphify_version": version,
        "dependency_versions": dependencies, "python": python_version,
        "tokensave_version": binary_version.trim(),
        "binary_sha256": file_sha256(&binary).ok_or("could not hash external binary")?,
        "external_build": metadata, "runner_build": BuildInfo::current(),
        "hardware": HardwareInfo::collect(), "runs": args.runs,
        "nodes": array(&graph, "nodes")?.len(), "edges": array(&graph, "links")?.len(),
        "snapshot_bytes": bytes.len(),
        "snapshot_sha256": file_sha256(first).ok_or("could not hash snapshot")?,
        "samples": samples, "summary": summarize(&steps.done),
        "limitations": [
            "Synthetic single-file fixture, not a representative benchmark",
            "Separate CLI processes; no warm resident-server latency",
            "No aggregate RSS/PSS, idle CPU, disk-growth, relevance or model-cost evaluation",
            "No production rollout or document enrichment decision",
            "HTML generated only; external assets and browser behavior untested",
            "Process-tree cancellation is only implemented on Linux",
            "Wall timings include interpreter startup; not performance acceptance data",
        ],
    });
    write_report(&args.output, &report)?;
    println!(
        "Passed fixture compatibility; report: {}",
        args.output.display()
    );
    Ok(())
}

fn export<'a>(tokensave: &'a str, project: &'a str, output: &'a str) -> Vec<&'a str> {
    vec![
        tokensave,
        "graphify-export",
        "--project",
        project,
        "--file",
        "core.rs",
        "--output",
        output,
    ]
}

fn summarize(steps: &[Step]) -> Value {
    let mut phases: BTreeMap<&str, Vec<f64>> = BTreeMap::new();
    for step in steps {
        phases.entry(&step.name).or_default().push(step.seconds);
    }
    let summary = phases.into_iter().map(|(phase, seconds)| {
        let row = json!({
            "count": seconds.len(), "median_seconds": stats::median(&seconds),
            "min_seconds": seconds.iter().copied().reduce(f64::min),
            "max_seconds": seconds.iter().copied().reduce(f64::max),
        });
        (phase.to_owned(), row)
    });
    Value::Object(summary.collect())
}

/// Graph that Graphify extracted in `folder`.
struct Extracted {
    data: Value,
    nodes: Vec<Value>,
    edges: Vec<Value>,
}

impl Extracted {
    fn read(folder: &Path) -> Result<Self> {
        let data = read_json(&folder.join("graphify-out/graph.json"))?;
        let nodes = array(&data, "nodes")?.to_vec();
        let edges = array(&data, "links")
            .or_else(|_| array(&data, "edges"))?
            .to_vec();
        require(
            endpoints_exist(&nodes, &edges),
            "Graphify edges have known endpoints",
        )?;
        Ok(Self { data, nodes, edges })
    }

    fn has_symbol(&self, name: &str) -> bool {
        self.nodes
            .iter()
            .any(|node| node["id"].as_str().is_some_and(|id| id.contains(name)))
    }
}

async fn coexistence(args: GraphifyCoexistenceArgs) -> Result<()> {
    check_unused(&args.output)?;
    require(
        Path::new(GNU_TIME).is_file(),
        "GNU /usr/bin/time is installed",
    )?;
    let metadata = read_metadata(&args.build_metadata)?;
    let binary = args.external_bin.canonicalize()?;
    let tokensave = text(&binary)?;
    let graphify = std::path::absolute(&args.graphify)?;
    let graphify = text(&graphify)?;
    let iso = IsolatedEnv::new("low")?;
    let root = iso.root().canonicalize()?.join("work");
    let repo = root.join("corpus");
    fs::create_dir_all(&repo)?;
    let mut steps = Steps {
        iso: &iso,
        deadline: Duration::from_secs(120),
        measure_usage: true,
        done: vec![],
    };
    let mut checks = Vec::new();

    let git = |arguments: &[&str]| {
        let mut command = isolated_git(&iso, &repo);
        command.args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "user.name=Graphify probe",
        ]);
        command
            .args(["-c", "user.email=probe@example.invalid"])
            .args(arguments);
        command
    };
    checked_output(&mut git(&["init", "-b", "main"])).await?;
    fs::write(repo.join(".gitignore"), ".tokensave/\ngraphify-out/\n")?;
    let source = repo.join("app.py");
    let code = "def helper():\n    return 1\n\ndef entry():\n    return helper()\n";
    fs::write(&source, code)?;
    fs::write(repo.join("README.md"), "The entry function calls helper.\n")?;
    checked_output(&mut git(&["add", "."])).await?;
    checked_output(&mut git(&["commit", "-m", "fixture"])).await?;

    let binary_version = steps
        .run("tokensave-version", &repo, &[tokensave, "--version"])
        .await?;
    let graphify_version = steps
        .run("graphify-version", &repo, &[graphify, "--version"])
        .await?;
    init_tokensave(&mut steps, "tokensave-init", &repo, tokensave).await?;
    let extract = [graphify, "extract", ".", "--code-only"];
    steps.run("graphify-extract", &repo, &extract).await?;

    let initial = Extracted::read(&repo)?;
    require(initial.has_symbol("helper"), "Graphify extracts helper")?;
    require(
        initial
            .nodes
            .iter()
            .all(|node| node["file_type"] != "document"),
        "code-only extraction skips documents",
    )?;
    checks.push("code_only_skips_document");
    let call = |edge: &Value| {
        edge["relation"] == "calls"
            && edge["confidence"] == "EXTRACTED"
            && edge["source_location"] == "L5"
    };
    require(
        initial.data["graph"]["schema_version"] == 1 && initial.edges.iter().any(call),
        "schema version and call provenance",
    )?;
    checks.push("version_and_call_provenance");
    steps
        .run(
            "tokensave-search",
            &repo,
            &[tokensave, "tool", "search", "helper"],
        )
        .await?;
    steps
        .run("graphify-explain", &repo, &[graphify, "explain", "helper"])
        .await?;

    // Records current behavior. It does not show that newer schemas work.
    let mut future_graph = initial.data.clone();
    future_graph["graph"]["schema_version"] = json!(999);
    let future = root.join("future.json");
    fs::write(&future, future_graph.to_string())?;
    let explain = [graphify, "explain", "helper", "--graph", text(&future)?];
    steps
        .run("graphify-future-schema-explain", &repo, &explain)
        .await?;
    checks.push("future_schema_accepted_by_explain");

    run_noops(&mut steps, "", &repo, tokensave, &extract).await?;

    fs::write(&source, code.replace("helper", "changed"))?;
    steps
        .run("tokensave-edit", &repo, &[tokensave, "sync", text(&repo)?])
        .await?;
    steps.run("graphify-edit", &repo, &extract).await?;
    let graph = Extracted::read(&repo)?;
    require(
        graph.has_symbol("changed") && !graph.has_symbol("helper"),
        "an uncommitted rename replaces the symbol",
    )?;
    checks.push("uncommitted_symbol_rename");

    let renamed = repo.join("renamed.py");
    fs::rename(&source, &renamed)?;
    steps.run("graphify-file-rename", &repo, &extract).await?;
    let from_old_file = |node: &Value| {
        let file = node["source_file"].as_str().map(Path::new);
        file.and_then(Path::file_name)
            .is_some_and(|name| name == "app.py")
    };
    let graph = Extracted::read(&repo)?;
    require(
        !graph.nodes.iter().any(from_old_file),
        "a file rename removes the old source",
    )?;
    checks.push("file_rename_prunes_old_source");

    // Without another code file, the deletion would leave nothing to extract.
    fs::write(repo.join("keep.py"), "def remaining():\n    return 2\n")?;
    fs::remove_file(&renamed)?;
    steps.run("graphify-delete", &repo, &extract).await?;
    require(
        !Extracted::read(&repo)?.has_symbol("changed"),
        "a deletion removes the symbols",
    )?;
    checks.push("deletion");

    let worktree = root.join("worktree");
    checked_output(&mut git(&[
        "worktree",
        "add",
        "-b",
        "other",
        text(&worktree)?,
    ]))
    .await?;
    fs::write(
        worktree.join("app.py"),
        "def worktree_only():\n    return 3\n",
    )?;
    steps.run("graphify-worktree", &worktree, &extract).await?;
    require(
        Extracted::read(&worktree)?.has_symbol("worktree_only")
            && !Extracted::read(&repo)?.has_symbol("worktree_only"),
        "worktrees have separate output",
    )?;
    checks.push("separate_worktree_output");

    let mut report = json!({
        "tokensave_version": binary_version.trim(), "graphify_version": graphify_version.trim(),
        "binary_sha256": file_sha256(&binary).ok_or("could not hash external binary")?,
        "external_build": metadata, "runner_build": BuildInfo::current(),
        "hardware": HardwareInfo::collect(),
        "initial_graph": {
            "nodes": initial.nodes.len(), "edges": initial.edges.len(),
            "metadata": initial.data["graph"],
            "sample_nodes": initial.nodes.iter().take(3).collect::<Vec<_>>(),
            "sample_edges": initial.edges.iter().take(3).collect::<Vec<_>>(),
        },
        "checks": checks.into_iter().map(|check| (check, true)).collect::<BTreeMap<_, _>>(),
        "artifact_bytes": artifact_bytes(&repo)?,
    });
    if let Some(original) = &args.benchmark_repo {
        let corpus = root.join("benchmark");
        report["benchmark_corpus"] = copy_corpus(&original.canonicalize()?, &corpus, &iso).await?;
        init_tokensave(&mut steps, "benchmark-tokensave-init", &corpus, tokensave).await?;
        steps
            .run("benchmark-graphify-extract", &corpus, &extract)
            .await?;
        run_noops(&mut steps, "benchmark-", &corpus, tokensave, &extract).await?;
        report["benchmark_artifact_bytes"] = artifact_bytes(&corpus)?;
    }
    let measurement = |step: &Step| {
        let (cpu, rss) = step.usage.unzip();
        json!({
            "step": step.name, "wall_seconds": step.seconds, "cpu_seconds": cpu,
            "peak_rss_kib": rss, "status": step.exit_code,
        })
    };
    report["measurements"] = steps.done.iter().map(measurement).collect();
    write_report(&args.output, &report)
}

/// Without a path, TokenSave uses an index of any parent directory, which can
/// belong to someone else, for example one in /tmp.
async fn init_tokensave(
    steps: &mut Steps<'_>,
    name: &str,
    project: &Path,
    tokensave: &str,
) -> Result<()> {
    let init = [
        tokensave,
        "init",
        text(project)?,
        "--no-git-hook",
        "--cpu-usage",
        "low",
    ];
    steps.run(name, project, &init).await?;
    require(
        project.join(".tokensave").is_dir(),
        "the project has its own index",
    )
}

async fn run_noops(
    steps: &mut Steps<'_>,
    prefix: &str,
    project: &Path,
    tokensave: &str,
    extract: &[&str],
) -> Result<()> {
    for index in 0..NOOP_RUNS {
        let name = format!("{prefix}tokensave-noop-{index}");
        steps
            .run(&name, project, &[tokensave, "sync", text(project)?])
            .await?;
        steps
            .run(&format!("{prefix}graphify-noop-{index}"), project, extract)
            .await?;
    }
    Ok(())
}

/// Copies the working-tree contents of tracked .rs and .py files.
async fn copy_corpus(original: &Path, corpus: &Path, iso: &IsolatedEnv) -> Result<Value> {
    let list = ["ls-files", "-z", "--", "*.rs", "*.py"];
    let listed = checked_output(isolated_git(iso, original).args(list)).await?;
    let revision = checked_output(isolated_git(iso, original).args(["rev-parse", "HEAD"])).await?;
    fs::create_dir(corpus)?;
    let (mut files, mut bytes) = (0, 0);
    for name in listed.split('\0').filter(|name| !name.is_empty()) {
        let relative = Path::new(name);
        let plain = |part: Component<'_>| matches!(part, Component::Normal(_));
        require(
            relative.components().all(plain),
            "tracked paths stay in the repository",
        )?;
        let source = original.join(relative);
        // This also rejects files below a symlinked directory.
        require(
            source.canonicalize()? == source,
            "the corpus has no symlinks",
        )?;
        files += 1;
        bytes += source.metadata()?.len();
        require(
            files <= MAX_CORPUS_FILES && bytes <= MAX_CORPUS_BYTES,
            "the corpus has at most 5000 files and 64 MiB",
        )?;
        let target = corpus.join(relative);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(&source, &target)?;
    }
    Ok(json!({
        "revision": revision.trim(), "files": files, "source_bytes": bytes,
        "scope": "tracked .rs/.py working-tree contents",
    }))
}

fn artifact_bytes(project: &Path) -> Result<Value> {
    Ok(json!({
        ".tokensave": tree_bytes(&project.join(".tokensave"))?,
        "graphify-out": tree_bytes(&project.join("graphify-out"))?,
    }))
}

fn tree_bytes(directory: &Path) -> Result<u64> {
    let mut total = 0;
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let metadata = entry.metadata()?;
        total += if metadata.is_dir() {
            tree_bytes(&entry.path())?
        } else {
            metadata.len()
        };
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_export() -> Value {
        json!({
            "directed": true, "multigraph": true,
            "graph": {
                "schema_version": 1, "tokensave_interchange_version": 1,
                "target_graphify_commit": GRAPHIFY_COMMIT, "truncated": false,
            },
            "nodes": [
                {"id": "a", "label": "core.rs::alpha", "source_file": "core.rs", "source_location": "L1"},
                {"id": "b", "label": "core.rs::beta", "source_file": "core.rs", "source_location": "L2"},
            ],
            "links": [{
                "source": "a", "target": "b", "relation": "calls",
                "confidence": "INFERRED", "tokensave_resolved_by": "exact-match",
            }],
        })
    }

    #[test]
    fn export_check_rejects_contract_violations() -> Result<()> {
        let valid = valid_export();
        check_export(&valid)?;
        assert_eq!(symbol_id(&valid, "beta")?, "b");
        for (pointer, value) in [
            ("/graph/schema_version", json!(999)),
            ("/graph/tokensave_interchange_version", json!(2)),
            ("/graph/target_graphify_commit", json!("other")),
            ("/graph/truncated", json!(true)),
            ("/multigraph", json!(false)),
            ("/nodes/1/id", json!("a")),
            ("/nodes/0/source_file", json!("other.rs")),
            ("/links/0/target", json!("missing")),
            ("/links/0/confidence", json!("EXTRACTED")),
            ("/links/0/relation", json!("contains")),
        ] {
            let mut graph = valid.clone();
            *graph.pointer_mut(pointer).ok_or("missing field")? = value;
            assert!(
                check_export(&graph).is_err(),
                "accepted a changed {pointer}"
            );
        }
        let mut leaking = valid;
        leaking["nodes"][0]["body"] = json!("{ beta() }");
        assert!(check_export(&leaking).is_err(), "accepted source text");
        Ok(())
    }

    #[test]
    fn usage_is_read_after_a_diagnostic() {
        let text = "Command exited with non-zero status 1\n0.25 0.50 2048\n";
        assert_eq!(parse_usage(text), Some((0.75, 2048)));
        assert_eq!(parse_usage(""), None);
    }

    #[test]
    fn summary_groups_steps_by_phase() {
        let step = |seconds| Step {
            name: "export".into(),
            seconds,
            exit_code: 0,
            usage: None,
        };
        let summary = summarize(&[step(3.0), step(1.0)]);
        assert_eq!(
            summary["export"],
            json!({"count": 2, "median_seconds": 2.0, "min_seconds": 1.0, "max_seconds": 3.0})
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn steps_enforce_exit_status_deadline_and_output_size() -> Result<()> {
        let iso = IsolatedEnv::new("low")?;
        let cwd = iso.root().to_path_buf();
        let deadline = Duration::from_millis(500);
        let mut steps = Steps {
            iso: &iso,
            deadline,
            measure_usage: false,
            done: vec![],
        };
        assert_eq!(steps.run("ok", &cwd, &["echo", "hi"]).await?, "hi\n");
        let refusal = Expect::Refusal;
        steps
            .run_expecting(refusal, "refused", &cwd, &["false"])
            .await?;
        assert!(steps
            .run_expecting(refusal, "accepted", &cwd, &["true"])
            .await
            .is_err());
        assert!(steps.run("failed", &cwd, &["false"]).await.is_err());
        let slow = steps.run("slow", &cwd, &["sleep", "60"]).await;
        assert!(slow.is_err_and(|error| error.to_string().contains("timed out")));
        let large = steps
            .run("large", &cwd, &["head", "-c", "1048577", "/dev/zero"])
            .await;
        assert!(large.is_err_and(|error| error.to_string().contains("1 MiB")));
        assert_eq!(steps.done.len(), 2, "failed steps are not samples");
        Ok(())
    }
}
