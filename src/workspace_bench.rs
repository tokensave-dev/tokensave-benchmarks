//! Discovery, separation, indexing, sync and search with several projects in
//! one folder.
//!
//! The pinned `tokensave-workspace` repository holds the TokenSave projects as
//! Git submodules. The runner measures it with one index for the whole
//! workspace, and with one index for each project.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use clap::Args;
use libsql::Connection;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::corpus_bench::graph;
use crate::isolation::IsolatedEnv;
use crate::manifest::{file_sha256, BuildInfo, HardwareInfo};
use crate::plugin_hooks::{check_out, checked, isolated, milliseconds};
use crate::process;
use crate::stats::shuffle;
use crate::stdio_mcp::{response_error, StdioMcp};

const SUITE: &str = include_str!("../benchmarks/workspace/suite.json");
/// Results that each project may return. The default differs between tools.
const SEARCH_LIMIT: u32 = 5;
const SERVER_START_DEADLINE: Duration = Duration::from_secs(30);
/// Searches that name every project.
const ALL_PROJECTS: &str = "all_projects";
/// Start of the summary that a sync prints, followed by the number of files.
const SYNC_DONE: &str = "sync done — ";
/// Name of the function that the sync check adds.
const MARKER: &str = "workspace_benchmark_marker";

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Args)]
pub struct WorkspaceArgs {
    #[arg(long = "external-bin")]
    binary: PathBuf,
    /// Directory with local clones named `workspace` and as the projects.
    #[arg(long)]
    sources: Option<PathBuf>,
    /// Override the embedded suite.
    #[arg(long)]
    suite: Option<PathBuf>,
    /// Complete index builds for each layout.
    #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u32).range(1..))]
    builds: u32,
    #[arg(long, default_value_t = 3)]
    warmup: u32,
    /// Timed syncs and searches of each kind. The 95th percentile needs at least 20.
    #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u32).range(1..))]
    repetitions: u32,
    #[arg(long, default_value_t = 47)]
    seed: u64,
    /// Fail if an answer differs from this report. Times are not compared.
    #[arg(long)]
    baseline: Option<PathBuf>,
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
    workspace: Workspace,
    projects: BTreeMap<String, Project>,
    /// The project whose MCP server gets the searches.
    served_project: String,
    changed_file: ChangedFile,
    searches: Vec<Search>,
}

#[derive(Deserialize)]
struct Workspace {
    url: String,
    /// This commit also pins every project.
    commit: String,
}

#[derive(Deserialize)]
struct Project {
    url: String,
    /// All projects whose code this one can use, from its `Cargo.toml`.
    depends_on: Vec<String>,
}

#[derive(Deserialize)]
struct ChangedFile {
    project: String,
    path: PathBuf,
}

/// A symbol that is defined in one project only.
#[derive(Deserialize)]
struct Search {
    symbol: String,
    project: String,
    file: String,
}

/// One checkout of the workspace with its own home directory.
struct Layout {
    iso: IsolatedEnv,
    root: PathBuf,
    /// Commit of each project.
    commits: BTreeMap<String, String>,
}

impl Layout {
    async fn new(suite: &Suite, sources: Option<&Path>) -> Result<Self> {
        let iso = IsolatedEnv::new("balanced")?;
        let root = iso.root().canonicalize()?.join("workspace");
        let source = |name: &str| sources.map(|path| path.join(name));
        check_out(
            &iso,
            &root,
            source("workspace").as_deref(),
            &suite.workspace.url,
            &suite.workspace.commit,
        )
        .await?;
        let git = Path::new("git");
        let mut commits = BTreeMap::new();
        for (name, project) in &suite.projects {
            let commit = checked(&iso, &root, git, &["rev-parse", &format!("HEAD:{name}")]).await?;
            let commit = commit.trim().to_owned();
            let directory = root.join(name);
            // Git leaves an empty directory for a submodule.
            fs::remove_dir(&directory)?;
            check_out(
                &iso,
                &directory,
                source(name).as_deref(),
                &project.url,
                &commit,
            )
            .await?;
            commits.insert(name.clone(), commit);
        }
        // Turns the clones into real submodules, whose `.git` is a file.
        checked(&iso, &root, git, &["submodule", "absorbgitdirs"]).await?;
        for name in suite.projects.keys() {
            if !root.join(name).join(".git").is_file() {
                return Err(format!("{name} is not a submodule").into());
            }
        }
        Ok(Self { iso, root, commits })
    }

    /// Builds a new index and returns the time.
    async fn build(&self, binary: &Path, directory: &Path) -> Result<Duration> {
        let index = directory.join(".tokensave");
        if index.exists() {
            fs::remove_dir_all(index)?;
        }
        self.timed(binary, directory, "init").await
    }

    async fn timed(&self, binary: &Path, directory: &Path, command: &str) -> Result<Duration> {
        let started = Instant::now();
        checked(&self.iso, directory, binary, &[command]).await?;
        Ok(started.elapsed())
    }

    /// Times a sync, which must report exactly `modified` changed files.
    async fn timed_sync(&self, binary: &Path, directory: &Path, modified: u32) -> Result<Duration> {
        let mut command = isolated(&self.iso, directory, binary);
        command.arg("sync");
        let started = Instant::now();
        let output = process::output(command, process::STEP_DEADLINE).await?;
        let elapsed = started.elapsed();
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !output.status.success() {
            return Err(format!("sync failed: {}", stderr.trim()).into());
        }
        let expected = format!("{SYNC_DONE}0 added, {modified} modified, 0 removed");
        if !stderr.contains(&expected) {
            return Err(format!("the sync did not report `{expected}`").into());
        }
        Ok(elapsed)
    }

    /// Repeated syncs without a change, and after a change in one file.
    async fn time_syncs(
        &self,
        args: &WorkspaceArgs,
        binary: &Path,
        directory: &Path,
        changed: &Path,
    ) -> Result<Value> {
        let mut unchanged = Vec::new();
        let mut one_file = Vec::new();
        for round in 0..args.warmup + args.repetitions {
            let idle = self.timed_sync(binary, directory, 0).await?;
            append(changed, &format!("// Change {round}\n"))?;
            let busy = self.timed_sync(binary, directory, 1).await?;
            if round >= args.warmup {
                unchanged.push(idle);
                one_file.push(busy);
            }
        }
        Ok(json!({"unchanged": milliseconds(&unchanged), "one_file": milliseconds(&one_file)}))
    }
}

pub async fn run(args: WorkspaceArgs) -> std::result::Result<bool, String> {
    execute(args).await.map_err(|error| error.to_string())
}

async fn execute(args: WorkspaceArgs) -> Result<bool> {
    let suite_text = match &args.suite {
        Some(path) => fs::read_to_string(path)?,
        None => SUITE.to_owned(),
    };
    let suite: Suite = serde_json::from_str(&suite_text)?;
    let baseline: Option<Value> = match &args.baseline {
        Some(path) => Some(serde_json::from_slice(&fs::read(path)?)?),
        None => None,
    };
    let binary = args.binary.canonicalize()?;

    println!("Measuring one index for the workspace");
    let shared = Layout::new(&suite, args.sources.as_deref()).await?;
    let version = checked(&shared.iso, shared.iso.root(), &binary, &["--version"]).await?;
    let (mut answers, shared_times, shared_files) =
        run_shared(&args, &suite, &binary, &shared).await?;
    println!("Measuring one index for each project");
    let separate = Layout::new(&suite, args.sources.as_deref()).await?;
    let (separate_answers, separate_times) =
        run_separate(&args, &suite, &binary, &separate, &shared_files).await?;
    answers.extend(separate_answers);

    let hardware = HardwareInfo::collect();
    let report = json!({
        "schema": 1,
        "binary": version.trim(),
        "binary_sha256": file_sha256(&binary).ok_or("could not hash the external binary")?,
        "lock_sha256": file_sha256(&args.lockfile).ok_or("could not hash the external lockfile")?,
        "build_features": args.features,
        "db_backend": args.db_backend,
        "extraction_mode": args.extraction_mode,
        "rustc": args.rustc_version,
        "runner_build": BuildInfo::current(),
        "hardware": {"os": hardware.os, "cpu": hardware.cpu_brand.unwrap_or_default(),
                     "logical_cpus": hardware.logical_cpus},
        "suite_sha256": hex::encode(Sha256::digest(&suite_text)),
        "workspace_commit": suite.workspace.commit,
        "project_commits": separate.commits,
        "builds": args.builds,
        "warmup": args.warmup,
        "repetitions": args.repetitions,
        "seed": args.seed,
        "answers": answers,
        "times": {"shared_index": shared_times, "separate_indexes": separate_times},
    });
    if let Some(parent) = args
        .output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    fs::write(&args.output, serde_json::to_string_pretty(&report)? + "\n")?;

    let Some(baseline) = baseline else {
        return Ok(true);
    };
    if baseline["suite_sha256"] != report["suite_sha256"] {
        return Err("the baseline has another suite".into());
    }
    let changes = changed_answers(&baseline["answers"], &report["answers"]);
    for change in &changes {
        eprintln!("differs from the baseline: {change}");
    }
    Ok(changes.is_empty())
}

/// One index in the workspace root. Also returns the indexed files.
async fn run_shared(
    args: &WorkspaceArgs,
    suite: &Suite,
    binary: &Path,
    layout: &Layout,
) -> Result<(Map<String, Value>, Value, BTreeSet<String>)> {
    let mut builds = Vec::new();
    for _ in 0..args.builds {
        builds.push(layout.build(binary, &layout.root).await?);
    }
    let database = graph::database(&layout.root)?;
    let db = graph::open(&database).await?;
    let files = indexed_files(&db).await?;
    let links = cross_project_links(&db, suite).await?;
    drop(db);
    let size = fs::metadata(&database)?.len();

    // A submodule without its own index must not get answers from the workspace.
    let mut refused = Map::new();
    for name in suite.projects.keys() {
        let mut command = isolated(&layout.iso, &layout.root.join(name), binary);
        command.args(["tool", "search", &suite.searches[0].symbol]);
        let output = process::output(command, process::STEP_DEADLINE).await?;
        let message = String::from_utf8_lossy(&output.stderr);
        refused.insert(
            name.clone(),
            json!(!output.status.success() && message.contains("no TokenSave index")),
        );
    }

    let listed = listed_projects(layout, binary).await?;
    let changed = layout
        .root
        .join(&suite.changed_file.project)
        .join(&suite.changed_file.path);
    let syncs = layout
        .time_syncs(args, binary, &layout.root, &changed)
        .await?;
    add_marker(suite, layout)?;
    layout.timed_sync(binary, &layout.root, 1).await?;
    let answers = json!({
        "shared_index_finds_a_new_function": has_marker(&layout.root).await?,
        "shared_index_lists_only_the_workspace": listed == [""],
        "submodule_without_index_is_refused": refused,
        "links_between_projects": links,
    });
    let times = json!({"build": milliseconds(&builds), "bytes": size, "sync": syncs});
    Ok((into_map(answers)?, times, files))
}

/// One index in each project.
async fn run_separate(
    args: &WorkspaceArgs,
    suite: &Suite,
    binary: &Path,
    layout: &Layout,
    shared_files: &BTreeSet<String>,
) -> Result<(Map<String, Value>, Value)> {
    let mut builds = vec![Duration::ZERO; args.builds as usize];
    let mut project_builds: BTreeMap<&str, Vec<Duration>> = BTreeMap::new();
    for total in &mut builds {
        for name in suite.projects.keys() {
            let elapsed = layout.build(binary, &layout.root.join(name)).await?;
            *total += elapsed;
            project_builds.entry(name).or_default().push(elapsed);
        }
    }
    let mut missing = Map::new();
    let mut size = 0;
    for name in suite.projects.keys() {
        let database = graph::database(&layout.root.join(name))?;
        size += fs::metadata(&database)?.len();
        let own = indexed_files(&graph::open(&database).await?).await?;
        missing.insert(name.clone(), compare_files(name, &own, shared_files));
    }
    let listed = listed_projects(layout, binary).await?;
    let expected: Vec<&String> = suite.projects.keys().collect();

    let searches = run_searches(args, suite, binary, layout).await?;
    let isolated_sync = check_sync(suite, binary, layout).await?;
    let project = layout.root.join(&suite.changed_file.project);
    let changed = project.join(&suite.changed_file.path);
    let syncs = layout.time_syncs(args, binary, &project, &changed).await?;

    let answers = json!({
        "separate_indexes_are_listed": listed.iter().collect::<Vec<_>>() == expected,
        "files_in_own_and_shared_index": missing,
        "sync_stays_in_its_project": isolated_sync,
        "searches": searches.answers,
    });
    let project_builds: BTreeMap<_, _> = project_builds
        .iter()
        .map(|(name, times)| (name, milliseconds(times)))
        .collect();
    let times = json!({
        "build_all": milliseconds(&builds),
        "build": project_builds,
        "bytes": size,
        "sync": syncs,
        "search": searches.times,
    });
    Ok((into_map(answers)?, times))
}

fn into_map(value: Value) -> Result<Map<String, Value>> {
    match value {
        Value::Object(map) => Ok(map),
        _ => Err("expected a JSON object".into()),
    }
}

fn append(path: &Path, text: &str) -> Result<()> {
    let mut file = File::options().append(true).open(path)?;
    file.write_all(text.as_bytes())?;
    Ok(())
}

async fn indexed_files(db: &Connection) -> Result<BTreeSet<String>> {
    let mut files = BTreeSet::new();
    let mut rows = db.query("SELECT path FROM files", ()).await?;
    while let Some(row) = rows.next().await? {
        files.insert(row.get(0)?);
    }
    Ok(files)
}

/// Counts the files of a project in its own index and in the shared one. Lists
/// those that only one of them has, without vendored code.
fn compare_files(project: &str, own: &BTreeSet<String>, shared: &BTreeSet<String>) -> Value {
    let prefix = format!("{project}/");
    let shared: BTreeSet<String> = shared
        .iter()
        .filter_map(|path| path.strip_prefix(&prefix).map(str::to_owned))
        .collect();
    let (vendored, missing): (Vec<&String>, Vec<&String>) = own
        .difference(&shared)
        .partition(|path| path.starts_with("vendor/"));
    json!({
        "own": own.len(),
        "shared": shared.len(),
        "vendored_only_in_own": vendored.len(),
        "only_in_own": missing,
        "only_in_shared": shared.difference(own).collect::<Vec<_>>(),
    })
}

/// Links whose ends are in two projects. Without a dependency such a link must
/// be wrong, because the source cannot use the target.
async fn cross_project_links(db: &Connection, suite: &Suite) -> Result<Value> {
    let mut rows = db
        .query(
            "SELECT s.file_path, t.file_path FROM edges e
             JOIN nodes s ON s.id = e.source JOIN nodes t ON t.id = e.target
             WHERE e.kind <> 'contains'",
            (),
        )
        .await?;
    let mut pairs: BTreeMap<String, u64> = BTreeMap::new();
    let (mut possible, mut impossible) = (0_u64, 0_u64);
    while let Some(row) = rows.next().await? {
        let (source, target): (String, String) = (row.get(0)?, row.get(1)?);
        let Some(allowed) = link_between_projects(suite, &source, &target) else {
            continue;
        };
        if allowed {
            possible += 1;
            continue;
        }
        impossible += 1;
        let pair = [&source, &target].map(|path| path.split('/').next().unwrap_or_default());
        *pairs.entry(pair.join(" -> ")).or_default() += 1;
    }
    Ok(json!({"possible": possible, "impossible": impossible, "impossible_by_pair": pairs}))
}

/// Whether the source's project depends on the target's. `None` for files of
/// one project and for files outside the projects.
fn link_between_projects(suite: &Suite, source: &str, target: &str) -> Option<bool> {
    let (source, _) = source.split_once('/')?;
    let (target, _) = target.split_once('/')?;
    if source == target || !suite.projects.contains_key(target) {
        return None;
    }
    let project = suite.projects.get(source)?;
    Some(project.depends_on.iter().any(|name| name == target))
}

/// The projects that `tokensave list` finds from the workspace root, relative to it.
async fn listed_projects(layout: &Layout, binary: &Path) -> Result<Vec<String>> {
    let output = checked(&layout.iso, &layout.root, binary, &["list"]).await?;
    let mut projects = parse_list(&output, &layout.root.to_string_lossy());
    projects.sort();
    Ok(projects)
}

/// A project outside `root` keeps its full path, so that it is not overlooked.
fn parse_list(output: &str, root: &str) -> Vec<String> {
    output
        .lines()
        .map(str::trim_start)
        .filter(|line| line.starts_with('/'))
        .filter_map(|line| line.split("  ").next())
        .map(str::trim_end)
        .map(|path| match path.strip_prefix(root) {
            Some("") => String::new(),
            Some(rest) if rest.starts_with('/') => rest[1..].to_owned(),
            _ => path.to_owned(),
        })
        .collect()
}

/// Hashes an index database with the changes that are still in its write-ahead log.
fn index_hashes(directory: &Path) -> Result<Vec<String>> {
    let database = graph::database(directory)?;
    let mut log = database.clone().into_os_string();
    log.push("-wal");
    let mut hashes = Vec::new();
    for path in [database, PathBuf::from(log)] {
        // An empty log holds no changes, just like a missing one.
        if fs::metadata(&path).is_ok_and(|file| file.len() > 0) {
            hashes.push(file_sha256(&path).ok_or("could not hash an index")?);
        }
    }
    Ok(hashes)
}

async fn has_marker(directory: &Path) -> Result<bool> {
    let db = graph::open(&graph::database(directory)?).await?;
    let mut rows = db
        .query("SELECT 1 FROM nodes WHERE name = ? LIMIT 1", [MARKER])
        .await?;
    Ok(rows.next().await?.is_some())
}

/// Adds the marker function to the changed file of the suite.
fn add_marker(suite: &Suite, layout: &Layout) -> Result<()> {
    let file = layout
        .root
        .join(&suite.changed_file.project)
        .join(&suite.changed_file.path);
    append(&file, &format!("\npub fn {MARKER}() {{}}\n"))
}

/// Adds a function to one project and syncs it. The function must be found
/// there and nowhere else, and no other index may change.
async fn check_sync(suite: &Suite, binary: &Path, layout: &Layout) -> Result<Value> {
    let project = &suite.changed_file.project;
    let directory = layout.root.join(project);
    let others: Vec<&String> = suite
        .projects
        .keys()
        .filter(|name| *name != project)
        .collect();
    let hashes = |names: &[&String]| -> Result<Vec<Vec<String>>> {
        names
            .iter()
            .map(|name| index_hashes(&layout.root.join(name)))
            .collect()
    };
    let before = hashes(&others)?;
    add_marker(suite, layout)?;
    checked(&layout.iso, &directory, binary, &["sync"]).await?;
    let unchanged = before == hashes(&others)?;
    let mut found_in = Vec::new();
    for name in suite.projects.keys() {
        if has_marker(&layout.root.join(name)).await? {
            found_in.push(name);
        }
    }
    Ok(json!({"new_function_found_in": found_in, "other_indexes_unchanged": unchanged}))
}

struct Searches {
    answers: Value,
    times: Value,
}

/// Searches from the MCP server of one project: in its own index, in one other
/// project, and in all projects at once.
async fn run_searches(
    args: &WorkspaceArgs,
    suite: &Suite,
    binary: &Path,
    layout: &Layout,
) -> Result<Searches> {
    let served = layout.root.join(&suite.served_project);
    let root = |name: &str| layout.root.join(name).to_string_lossy().into_owned();
    let all: Vec<String> = suite.projects.keys().map(|name| root(name)).collect();
    let mut calls = Vec::new();
    for search in &suite.searches {
        let base = json!({"query": search.symbol, "limit": SEARCH_LIMIT, "format": "json"});
        let with_roots = |roots: Value| {
            let mut arguments = base.clone();
            arguments["graph_root"] = roots;
            arguments
        };
        calls.push(("served_project", search, base.clone()));
        if search.project != suite.served_project {
            calls.push((
                "one_other_project",
                search,
                with_roots(json!(root(&search.project))),
            ));
        }
        calls.push((ALL_PROJECTS, search, with_roots(json!(all))));
    }

    let mut command = isolated(&layout.iso, &served, binary);
    command.stderr(Stdio::null());
    let mut server = StdioMcp::spawn(command, &served, false)?;
    server
        .initialize(
            "2025-03-26",
            "tokensave-bench",
            env!("CARGO_PKG_VERSION"),
            SERVER_START_DEADLINE,
        )
        .await?;
    let mut times: BTreeMap<&str, Vec<Duration>> = BTreeMap::new();
    let mut found: Vec<Option<Value>> = vec![None; calls.len()];
    for round in 0..args.warmup + args.repetitions {
        let mut order: Vec<usize> = (0..calls.len()).collect();
        shuffle(&mut order, args.seed.wrapping_add(u64::from(round)));
        for index in order {
            let (scope, search, arguments) = &calls[index];
            let started = Instant::now();
            let response = server.call("tokensave_search", arguments).await?;
            let elapsed = started.elapsed();
            if let Some(error) = response_error(&response) {
                return Err(format!("search for {} failed: {error}", search.symbol).into());
            }
            let answer = describe_hits(&response, search, *scope == ALL_PROJECTS);
            // An answer that changes between calls has no single correct value.
            match &found[index] {
                Some(earlier) if *earlier != answer => {
                    return Err(format!("{} got two different answers", search.symbol).into());
                }
                _ => found[index] = Some(answer),
            }
            if round >= args.warmup {
                times.entry(scope).or_default().push(elapsed);
            }
        }
    }
    server.close().await;

    let mut answers: BTreeMap<&str, Map<String, Value>> = BTreeMap::new();
    for ((scope, search, _), answer) in calls.iter().zip(found) {
        answers
            .entry(scope)
            .or_default()
            .insert(search.symbol.clone(), json!(answer));
    }
    let times: BTreeMap<_, _> = times
        .iter()
        .map(|(scope, samples)| (scope, milliseconds(samples)))
        .collect();
    Ok(Searches {
        answers: json!(answers),
        times: json!(times),
    })
}

/// The position of the definition in the result list. For a search in several
/// projects, also whether every hit names its project.
fn describe_hits(response: &Value, search: &Search, several_projects: bool) -> Value {
    let hits: Vec<Value> = response["result"]["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|block| serde_json::from_str::<Vec<Value>>(block["text"].as_str()?).ok())
        .flatten()
        .collect();
    let position = hits.iter().position(|hit| {
        hit["name"] == search.symbol.as_str() && hit["file"] == search.file.as_str()
    });
    let mut answer = json!({
        "definition_at": position.map(|index| index + 1),
        "hits": hits.len(),
    });
    if several_projects {
        let named = |hit: &Value| {
            ["graph_root", "root", "project"]
                .iter()
                .any(|field| hit[field].is_string())
        };
        answer["hits_name_their_project"] = json!(!hits.is_empty() && hits.iter().all(named));
    }
    answer
}

/// Paths of the values that differ.
fn changed_answers(before: &Value, after: &Value) -> Vec<String> {
    fn compare(path: &str, before: &Value, after: &Value, changes: &mut Vec<String>) {
        match (before, after) {
            (Value::Object(old), Value::Object(new)) => {
                let keys: BTreeSet<&String> = old.keys().chain(new.keys()).collect();
                for key in keys {
                    compare(&format!("{path}/{key}"), &before[key], &after[key], changes);
                }
            }
            _ if before != after => changes.push(format!("{path} was {before}, now {after}")),
            _ => {}
        }
    }
    let mut changes = Vec::new();
    compare("", before, after, &mut changes);
    changes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn suite() -> Suite {
        serde_json::from_str(SUITE).unwrap()
    }

    #[test]
    fn suite_names_only_its_own_projects() {
        let suite = suite();
        assert_eq!(suite.workspace.commit.len(), 40);
        let known = |name: &String| suite.projects.contains_key(name);
        assert!(known(&suite.served_project) && known(&suite.changed_file.project));
        assert!(suite.searches.iter().all(|search| known(&search.project)));
        for project in suite.projects.values() {
            assert!(project.depends_on.iter().all(known));
            // The list must be complete, because it is not followed further.
            for name in &project.depends_on {
                for indirect in &suite.projects[name].depends_on {
                    assert!(project.depends_on.contains(indirect));
                }
            }
        }
    }

    #[test]
    fn a_link_against_the_dependencies_is_impossible() {
        let suite = suite();
        let link = |source, target| link_between_projects(&suite, source, target);
        assert_eq!(link("mcp/src/a.rs", "core/src/b.rs"), Some(true));
        assert_eq!(link("core/src/b.rs", "mcp/src/a.rs"), Some(false));
        assert_eq!(link("core/src/b.rs", "core/src/c.rs"), None);
        assert_eq!(link("README.md", "core/src/c.rs"), None);
        assert_eq!(link("core/src/c.rs", "scripts/check.py"), None);
    }

    #[test]
    fn reads_the_project_list() {
        let output = "Found 3 tokensave project(s):\n\n  /w/cli      86.1 MB      — tokens\n  /w     1 MB\n  /work  1 MB\n\nTotal: 87 MB\n";
        assert_eq!(parse_list(output, "/w"), ["cli", "", "/work"]);
    }

    #[test]
    fn files_of_one_index_are_compared_with_the_other() {
        let set = |paths: &[&str]| paths.iter().map(|path| (*path).to_owned()).collect();
        let own = set(&["src/a.rs", "build/b.rs", "vendor/c.rs"]);
        let shared = set(&["p/src/a.rs", "p/d.rs", "q/e.rs"]);
        let result = compare_files("p", &own, &shared);
        assert_eq!(
            result,
            json!({"own": 3, "shared": 2, "vendored_only_in_own": 1,
                "only_in_own": ["build/b.rs"], "only_in_shared": ["d.rs"]})
        );
    }

    #[test]
    fn finds_the_definition_among_the_hits() {
        let search = Search {
            symbol: "Server".to_owned(),
            project: "p".to_owned(),
            file: "src/a.rs".to_owned(),
        };
        let response = |hits: Value| {
            json!({"result": {"content": [
                {"text": "tokensave_graph: federated across 2 root(s)"},
                {"text": hits.to_string()}]}})
        };
        let hits =
            json!([{"name": "Server", "file": "src/b.rs"}, {"name": "Server", "file": "src/a.rs"}]);
        assert_eq!(
            describe_hits(&response(hits.clone()), &search, false),
            json!({"definition_at": 2, "hits": 2})
        );
        assert_eq!(
            describe_hits(&response(hits), &search, true)["hits_name_their_project"],
            false
        );
        let named = json!([{"name": "Other", "file": "src/a.rs", "graph_root": "/w/p"}]);
        assert_eq!(
            describe_hits(&response(named), &search, true),
            json!({"definition_at": null, "hits": 1, "hits_name_their_project": true})
        );
    }

    #[test]
    fn reports_every_changed_answer() {
        let before = json!({"a": {"b": 1, "c": [1]}, "d": true});
        assert!(changed_answers(&before, &before).is_empty());
        let after = json!({"a": {"b": 2, "c": [1]}, "e": true});
        assert_eq!(changed_answers(&before, &after).len(), 3);
    }
}
