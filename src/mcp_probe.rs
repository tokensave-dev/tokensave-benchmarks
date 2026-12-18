//! Run the language-specific MCP tool matrix on pinned, disposable projects.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use clap::Args;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::isolation::IsolatedEnv;
use crate::manifest::{file_sha256, BuildInfo, HardwareInfo};
use crate::mcp_footprint::{checked_output, checkout};
use crate::stdio_mcp::{response_error, StdioMcp};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Args)]
pub struct ProbeArgs {
    #[arg(long = "external-bin", alias = "binary")]
    binary: Option<PathBuf>,
    #[arg(long)]
    config: PathBuf,
    #[arg(long)]
    output: PathBuf,
    #[arg(long, num_args = 1..)]
    repos: Vec<String>,
    #[arg(long, num_args = 1..)]
    tools: Vec<String>,
    #[arg(long)]
    fresh_per_tool: bool,
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    timeout_seconds: Option<u64>,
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
}

#[derive(Deserialize)]
struct Config {
    repos: Vec<Repository>,
}

#[derive(Deserialize)]
struct Repository {
    name: String,
    path: PathBuf,
    rev: String,
    languages: Vec<String>,
}

const DISCOVERY: [(&str, &str, &str); 4] = [
    ("ids", "id", "__missing__"),
    ("qnames", "qualified_name", "__missing__"),
    ("names", "name", "main"),
    ("files", "file", "src/lib.rs"),
];

pub async fn run(args: ProbeArgs) -> std::result::Result<bool, String> {
    execute(args).await.map_err(|error| error.to_string())
}

async fn execute(args: ProbeArgs) -> Result<bool> {
    let binary = args
        .binary
        .clone()
        .or_else(|| std::env::var_os("TOKENSAVE_BIN").map(PathBuf::from))
        .ok_or("pass --external-bin or set TOKENSAVE_BIN")?
        .canonicalize()?;
    let config: Config = toml::from_str(&fs::read_to_string(&args.config)?)?;
    let suites: Map<String, Value> =
        serde_json::from_str(include_str!("../scripts/mcp_probe/probes.json"))?;
    let deadline = Duration::from_secs(args.timeout_seconds.unwrap_or(if args.fresh_per_tool {
        60
    } else {
        30
    }));
    let lock_sha256 = file_sha256(&args.lockfile).ok_or("could not hash the external lockfile")?;
    let selected: Vec<_> = config
        .repos
        .iter()
        .filter(|repo| args.repos.is_empty() || args.repos.contains(&repo.name))
        .collect();
    let mut names = HashSet::new();
    if selected.is_empty()
        || args
            .repos
            .iter()
            .any(|name| !selected.iter().any(|repo| repo.name == *name))
    {
        return Err("select at least one configured repository".into());
    }
    for repo in &selected {
        if repo.name.is_empty()
            || !repo
                .name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
            || !names.insert(&repo.name)
        {
            return Err(format!("invalid or duplicate repository name {}", repo.name).into());
        }
        if repo.languages.is_empty()
            || repo
                .languages
                .iter()
                .any(|language| !suites.contains_key(language))
        {
            return Err(format!("{} has an empty or unknown language probe set", repo.name).into());
        }
    }

    fs::create_dir_all(&args.output)?;
    let mut log = File::create_new(args.output.join("probes.tsv"))?;
    let version_env = IsolatedEnv::new("balanced")?;
    let mut command = Command::new(&binary);
    version_env.configure_command(&mut command);
    let version = checked_output(command.arg("--version")).await?;
    let mut datasets = Map::new();
    let mut complete = true;
    for repo in selected {
        let iso = IsolatedEnv::new("balanced")?;
        let source = if repo.path.is_absolute() {
            repo.path.clone()
        } else {
            args.config
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(&repo.path)
        };
        let project = iso.root().join("project");
        let commit = async {
            let commit = checkout(&source.canonicalize()?, &repo.rev, &project, &iso).await?;
            let mut command = Command::new(&binary);
            iso.configure_command(&mut command);
            command
                .current_dir(&project)
                .arg("init")
                .arg(&project)
                .args(["--no-git-hook", "--cpu-usage", "balanced"]);
            checked_output(&mut command).await?;
            Ok::<_, Box<dyn std::error::Error>>(commit)
        }
        .await;
        let commit = match commit {
            Ok(commit) => commit,
            Err(error) => {
                complete = false;
                write_row(
                    &mut log,
                    &repo.name,
                    "_init_",
                    &json!({}),
                    "BAD",
                    &error.to_string(),
                )?;
                datasets.insert(
                    repo.name.clone(),
                    json!({"revision": repo.rev, "error": error.to_string()}),
                );
                continue;
            }
        };
        datasets.insert(
            repo.name.clone(),
            json!({"revision": repo.rev, "commit": commit, "languages": repo.languages}),
        );
        let stderr = args.output.join(format!("{}.stderr", repo.name));
        let result = probe_repository(
            &args, repo, &binary, &project, &iso, &stderr, &suites, deadline, &mut log,
        )
        .await;
        if let Err(error) = result {
            complete = false;
            write_row(
                &mut log,
                &repo.name,
                "_init_",
                &json!({}),
                "BAD",
                &error.to_string(),
            )?;
        }
    }
    let report = json!({
        "binary_version": version.trim(), "binary_sha256": file_sha256(&binary).ok_or("could not hash external binary")?,
        "hardware": HardwareInfo::collect(), "runner_build": BuildInfo::current(),
        "build_features": args.features, "db_backend": args.db_backend, "extraction_mode": args.extraction_mode,
        "lock_sha256": lock_sha256, "rustc": args.rustc_version, "warmup": 0, "seed": null,
        "queries_per_tool": 5, "fresh_per_tool": args.fresh_per_tool, "timeout_seconds": deadline.as_secs(),
        "datasets": datasets,
    });
    fs::write(
        args.output.join("manifest.json"),
        serde_json::to_string_pretty(&report)? + "\n",
    )?;
    Ok(complete)
}

#[allow(clippy::too_many_arguments)]
async fn probe_repository(
    args: &ProbeArgs,
    repo: &Repository,
    binary: &Path,
    project: &Path,
    iso: &IsolatedEnv,
    stderr: &Path,
    suites: &Map<String, Value>,
    deadline: Duration,
    log: &mut File,
) -> Result<()> {
    let mut client = open(binary, project, iso, stderr).await?;
    let discovered = discover(&mut client).await?;
    let mut probes = Map::new();
    for language in &repo.languages {
        let cases = suites[language]
            .as_object()
            .ok_or("invalid probe dataset")?;
        probes.extend(cases.clone());
    }
    if !args.tools.is_empty() {
        for tool in &args.tools {
            if !probes.contains_key(tool) {
                return Err(format!("{} has no probes for {tool}", repo.name).into());
            }
        }
        probes.retain(|tool, _| args.tools.contains(tool));
    }
    let mut active = Some(client);
    for (tool, cases) in probes {
        let cases = cases.as_array().ok_or("invalid probe case list")?;
        if args.fresh_per_tool {
            if let Some(client) = active.take() {
                client.close().await;
            }
        }
        for case in cases {
            if active.is_none() {
                active = Some(open(binary, project, iso, stderr).await?);
            }
            let mut query = case.clone();
            substitute(&mut query, &discovered);
            let started = Instant::now();
            let response = active
                .as_mut()
                .ok_or("missing MCP client")?
                .request_with_timeout(
                    "tools/call",
                    json!({"name": tool, "arguments": query}),
                    deadline,
                )
                .await;
            let (status, detail) = classify(&response, started.elapsed());
            write_row(log, &repo.name, &tool, &query, status, &detail)?;
            if response.is_err() {
                if let Some(client) = active.take() {
                    client.close().await;
                }
                if args.fresh_per_tool && status == "TIMEOUT" {
                    break;
                }
            }
        }
    }
    if let Some(client) = active {
        client.close().await;
    }
    Ok(())
}

async fn open(binary: &Path, project: &Path, iso: &IsolatedEnv, stderr: &Path) -> Result<StdioMcp> {
    let mut command = Command::new(binary);
    iso.configure_command(&mut command);
    command.current_dir(project).stderr(Stdio::from(
        File::options().create(true).append(true).open(stderr)?,
    ));
    let mut client = StdioMcp::spawn(command, project, false)?;
    client
        .initialize(
            "2024-11-05",
            "tokensave-probe",
            "1",
            Duration::from_secs(15),
        )
        .await?;
    Ok(client)
}

async fn discover(client: &mut StdioMcp) -> Result<BTreeMap<String, String>> {
    let mut values: BTreeMap<_, Vec<_>> = DISCOVERY
        .into_iter()
        .map(|(key, _, _)| (key, Vec::new()))
        .collect();
    for query in ["main", "new", "Error", "Config", "Display"] {
        let response = client
            .request_with_timeout(
                "tools/call",
                json!({"name": "tokensave_search", "arguments": {"query": query}}),
                Duration::from_secs(15),
            )
            .await?;
        let Some(value) = payload(&response) else {
            continue;
        };
        let items = value.as_array().or_else(|| {
            ["results", "items", "matches"]
                .into_iter()
                .find_map(|field| value[field].as_array().filter(|items| !items.is_empty()))
        });
        for item in items.into_iter().flatten().take(20) {
            for (key, field, _) in DISCOVERY {
                let found = item[field]
                    .as_str()
                    .filter(|value| !value.is_empty())
                    .or_else(|| {
                        (field == "file")
                            .then(|| item["file_path"].as_str())
                            .flatten()
                    });
                if let Some(found) = found {
                    add_discovery(
                        values.get_mut(key).ok_or("missing discovery column")?,
                        found,
                    );
                }
            }
        }
    }
    for id in values["ids"].clone() {
        if values["qnames"].len() == 5 {
            break;
        }
        let response = client
            .request_with_timeout(
                "tools/call",
                json!({"name": "tokensave_node", "arguments": {"node_id": id}}),
                Duration::from_secs(10),
            )
            .await?;
        if let Some(value) = payload(&response) {
            if let Some(qualified_name) = value["qualified_name"].as_str() {
                add_discovery(
                    values.get_mut("qnames").ok_or("missing qualified names")?,
                    qualified_name,
                );
            }
        }
    }
    let mut replacements = BTreeMap::new();
    for (key, _, fallback) in DISCOVERY {
        for index in 0..5 {
            replacements.insert(
                format!("__discovered_{key}_{index}__"),
                values[key]
                    .get(index)
                    .cloned()
                    .unwrap_or_else(|| fallback.into()),
            );
        }
    }
    Ok(replacements)
}

fn add_discovery(values: &mut Vec<String>, found: &str) {
    if values.len() < 5 && !found.is_empty() && !values.iter().any(|value| value == found) {
        values.push(found.into());
    }
}

fn payload(response: &Value) -> Option<Value> {
    if response_error(response).is_some() {
        return None;
    }
    response["result"]["content"]
        .as_array()?
        .iter()
        .filter_map(|block| block["text"].as_str())
        .find_map(|text| serde_json::from_str(text).ok())
}

fn substitute(value: &mut Value, replacements: &BTreeMap<String, String>) {
    match value {
        Value::String(text) => {
            if let Some(replacement) = replacements.get(text) {
                text.clone_from(replacement);
            }
        }
        Value::Array(values) => values
            .iter_mut()
            .for_each(|value| substitute(value, replacements)),
        Value::Object(object) => object
            .values_mut()
            .for_each(|value| substitute(value, replacements)),
        _ => {}
    }
}

fn classify(
    response: &std::result::Result<Value, String>,
    elapsed: Duration,
) -> (&'static str, String) {
    let response = match response {
        Ok(response) => response,
        Err(error) if error.ends_with("MCP request timed out") => {
            return ("TIMEOUT", format!("{:.1}s", elapsed.as_secs_f64()))
        }
        Err(error) => return ("BAD", error.clone()),
    };
    if let Some(error) = response.get("error") {
        return (
            "ERROR",
            error["message"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| error.to_string()),
        );
    }
    let result = &response["result"];
    if !result.is_object() {
        return ("BAD", "no result".into());
    }
    let text = result["content"][0]["text"].as_str().unwrap_or_default();
    if result["isError"] == true {
        return ("ERROR", text.into());
    }
    if text.trim().is_empty() {
        let detail = if result["content"].as_array().is_none_or(Vec::is_empty) {
            "no content"
        } else {
            "blank"
        };
        return ("EMPTY", detail.into());
    }
    if elapsed > Duration::from_secs(10) {
        ("SLOW", format!("{:.1}s", elapsed.as_secs_f64()))
    } else {
        ("OK", format!("{:.2}s", elapsed.as_secs_f64()))
    }
}

fn write_row(
    log: &mut File,
    repo: &str,
    tool: &str,
    query: &Value,
    status: &str,
    detail: &str,
) -> Result<()> {
    let query: String = query.to_string().chars().take(120).collect();
    let detail: String = detail
        .replace(['\n', '\r', '\t'], " ")
        .chars()
        .take(100)
        .collect();
    writeln!(log, "{repo}\t{tool}\t{query}\t{status}\t{detail}")?;
    log.flush()?;
    Ok(())
}
