//! External MCP startup, schema footprint, and query latency measurements.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use clap::Args;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::isolation::IsolatedEnv;
use crate::manifest::{file_sha256, BuildInfo, HardwareInfo};
use crate::stats::median;
use crate::stdio_mcp::{response_error, StdioMcp};

const DEADLINE: Duration = Duration::from_secs(300);
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Args)]
pub struct FootprintArgs {
    #[arg(long = "external-bin", alias = "binary")]
    binary: Option<PathBuf>,
    /// Local Git repository containing the pinned fixture.
    #[arg(long)]
    repo: PathBuf,
    /// Exact commit SHA or a local tag.
    #[arg(long)]
    rev: String,
    #[arg(long)]
    output_dir: PathBuf,
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u32).range(1..))]
    runs: u32,
    #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u32).range(1..))]
    query_runs: u32,
    #[arg(long, num_args = 1.., default_values = ["main", "init", "parse", "error", "config"])]
    search_queries: Vec<String>,
    /// Feature tier of the external binary.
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
struct QueryFile {
    query: Vec<crate::retrieval::Query>,
}

pub async fn run(args: FootprintArgs) -> std::result::Result<(), String> {
    execute(args).await.map_err(|error| error.to_string())
}

async fn execute(args: FootprintArgs) -> Result<()> {
    let binary = args
        .binary
        .clone()
        .or_else(|| std::env::var_os("TOKENSAVE_BIN").map(PathBuf::from))
        .ok_or("pass --external-bin or set TOKENSAVE_BIN")?
        .canonicalize()?;
    let repo = args.repo.canonicalize()?;
    let lock_sha256 = file_sha256(&args.lockfile).ok_or("could not hash the external lockfile")?;
    let iso = IsolatedEnv::new("balanced")?;
    let project = iso.root().join("project");
    let commit = checkout(&repo, &args.rev, &project, &iso).await?;
    let mut command = Command::new(&binary);
    iso.configure_command(&mut command);
    let version = checked_output(command.arg("--version")).await?;
    let hardware = HardwareInfo::collect();

    let without_index = cold_starts(&binary, &project, args.runs).await?;
    let mut command = Command::new(&binary);
    iso.configure_command(&mut command);
    command
        .current_dir(&project)
        .arg("init")
        .arg(&project)
        .args(["--no-git-hook", "--cpu-usage", "balanced"]);
    let started = Instant::now();
    checked_output(&mut command).await?;
    let index_ms = milliseconds(started.elapsed());
    let index_bytes = directory_bytes(&project.join(".tokensave"))?;
    let footprint = footprint(&binary, &project, &args.output_dir).await?;
    let with_index = cold_starts(&binary, &project, args.runs).await?;
    let latency = query_latency(&binary, &project, &args).await?;

    let report = json!({
        "command": std::env::args_os().map(|arg| arg.to_string_lossy().into_owned()).collect::<Vec<_>>(),
        "binary_version": version.trim(),
        "binary_sha256": file_sha256(&binary).ok_or("could not hash the external binary")?,
        "repository_commit": commit,
        "host": {
            "platform": hardware.os, "machine": hardware.arch, "processor": hardware.cpu_brand,
            "cpus": hardware.logical_cpus, "python": null,
        },
        "hardware": hardware,
        "runner_build": BuildInfo::current(),
        "build_features": args.features,
        "db_backend": args.db_backend,
        "extraction_mode": args.extraction_mode,
        "lock_sha256": lock_sha256,
        "rustc": args.rustc_version,
        "seed": null,
        "cold_start_runs": args.runs,
        "query_warmup": 1,
        "query_repetitions": args.query_runs,
        "tokenizers": {"chars/4": "Unicode character count / 4 (rounded down)", "tiktoken": null},
        "disclosures": [
            "OS file caches are not flushed between cold-start spawns.",
            "p95 is flagged p95_reliable=false when runs < 20.",
            "The Rust runner reports the chars/4 estimate."
        ],
        "cold_start_without_index": without_index,
        "init": {"wall_ms": (index_ms * 10.0).round() / 10.0, "tokensave_dir_bytes": index_bytes},
        "footprint": footprint,
        "cold_start_with_index": with_index,
        "query_latency": latency,
    });
    write_json(&args.output_dir.join("results.json"), &report)?;
    println!("{}", serde_json::to_string_pretty(&footprint)?);
    Ok(())
}

pub(crate) fn isolated_git(iso: &IsolatedEnv, cwd: &Path) -> Command {
    let mut command = Command::new("git");
    iso.configure_command(&mut command);
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            command.env_remove(key);
        }
    }
    command
        .current_dir(cwd)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["-c", "core.hooksPath="]);
    command
}

pub(crate) async fn checked_output(command: &mut Command) -> Result<String> {
    let program = command.get_program().to_string_lossy().into_owned();
    let command = std::mem::replace(command, Command::new(&program));
    let output = tokio::time::timeout(
        Duration::from_secs(600),
        tokio::process::Command::from(command)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| format!("{program} timed out"))??;
    if !output.status.success() {
        return Err(format!(
            "{program} exited {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim(),
        )
        .into());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub(crate) async fn checkout(
    repo: &Path,
    rev: &str,
    project: &Path,
    iso: &IsolatedEnv,
) -> Result<String> {
    let revision = if rev.len() == 40 && rev.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        rev.to_owned()
    } else {
        format!("refs/tags/{rev}")
    };
    let expected = checked_output(isolated_git(iso, repo).args([
        "rev-parse",
        "--verify",
        "--end-of-options",
        &format!("{revision}^{{commit}}"),
    ]))
    .await?;
    let expected = expected.trim();
    checked_output(isolated_git(iso, iso.root()).args([
        OsStr::new("clone"),
        OsStr::new("--quiet"),
        OsStr::new("--no-checkout"),
        OsStr::new("--no-hardlinks"),
        OsStr::new("--"),
        repo.as_os_str(),
        project.as_os_str(),
    ]))
    .await?;
    checked_output(isolated_git(iso, project).args(["checkout", "--quiet", "--detach", expected]))
        .await?;
    let actual = checked_output(isolated_git(iso, project).args(["rev-parse", "HEAD"])).await?;
    if actual.trim() != expected {
        return Err(format!("expected {expected}, checked out {}", actual.trim()).into());
    }
    if project.join(".tokensave").symlink_metadata().is_ok() {
        return Err("fixture contains a tracked .tokensave path".into());
    }
    Ok(expected.to_owned())
}

struct Handshake {
    initialize_ms: f64,
    tools_list_ms: f64,
    initialize: Value,
    tools_list: Value,
}

async fn handshake(
    binary: &Path,
    project: &Path,
    iso: &IsolatedEnv,
    toolset: Option<&str>,
) -> Result<(StdioMcp, Handshake)> {
    let mut command = Command::new(binary);
    iso.configure_command(&mut command);
    command.current_dir(project).stderr(Stdio::null());
    if let Some(toolset) = toolset {
        command.env("TOKENSAVE_TOOLS", toolset);
    }
    let started = Instant::now();
    let mut client = StdioMcp::spawn(command, project, true)?;
    let (initialized, initialize) = client
        .initialize("2025-06-18", "footprint-probe", "1", DEADLINE)
        .await?;
    let tools_list = checked_request(&mut client, "tools/list", json!({})).await?;
    let tools_list_ms = milliseconds(started.elapsed());
    if !tools_list["tools"].is_array() {
        return Err("tools/list result is missing the tools array".into());
    }
    Ok((
        client,
        Handshake {
            initialize_ms: milliseconds(initialized.duration_since(started)),
            tools_list_ms,
            initialize: initialize["result"].clone(),
            tools_list,
        },
    ))
}

async fn checked_request(client: &mut StdioMcp, method: &str, params: Value) -> Result<Value> {
    let mut response = client
        .request_with_timeout(method, params, DEADLINE)
        .await?;
    if let Some(error) = response_error(&response) {
        return Err(format!("{method}: {error}").into());
    }
    Ok(response["result"].take())
}

async fn cold_starts(binary: &Path, project: &Path, runs: u32) -> Result<Value> {
    let mut initialize = Vec::new();
    let mut list = Vec::new();
    for _ in 0..runs {
        let iso = IsolatedEnv::new("balanced")?;
        let (client, measured) = handshake(binary, project, &iso, None).await?;
        client.close().await;
        initialize.push(measured.initialize_ms);
        list.push(measured.tools_list_ms);
    }
    Ok(json!({
        "to_initialize_ms": summary(&initialize)?,
        "to_first_tools_list_ms": summary(&list)?,
    }))
}

async fn footprint(binary: &Path, project: &Path, output: &Path) -> Result<Value> {
    fs::create_dir_all(output)?;
    let mut rows = Map::new();
    for toolset in ["core", "full"] {
        let iso = IsolatedEnv::new("balanced")?;
        let (client, measured) = handshake(binary, project, &iso, Some(toolset)).await?;
        client.close().await;
        let initialize = measured.initialize.to_string();
        let tools_list = measured.tools_list.to_string();
        fs::write(
            output.join(format!("initialize-{toolset}.json")),
            &initialize,
        )?;
        fs::write(
            output.join(format!("tools-list-{toolset}.json")),
            &tools_list,
        )?;
        let instructions = measured.initialize["instructions"]
            .as_str()
            .unwrap_or_default();
        let texts = [
            ("initialize_result", initialize.as_str()),
            ("instructions", instructions),
            ("tools_list_result", tools_list.as_str()),
        ];
        let bytes: Map<_, _> = texts
            .iter()
            .map(|(key, text)| ((*key).into(), json!(text.len())))
            .collect();
        let tokens: Map<_, _> = texts
            .iter()
            .map(|(key, text)| ((*key).into(), json!(text.chars().count() / 4)))
            .collect();
        let mut row = json!({
            "tools": measured.tools_list["tools"].as_array().ok_or("missing tools")?.len(),
            "bytes": bytes,
            "tokens": {"chars/4": tokens},
        });
        row["bytes"]["tools_list_plus_instructions"] = json!(tools_list.len() + instructions.len());
        rows.insert(toolset.into(), row);
    }
    Ok(Value::Object(rows))
}

async fn query_latency(binary: &Path, project: &Path, args: &FootprintArgs) -> Result<Value> {
    let suite: QueryFile = toml::from_str(include_str!("../benchmarks/queries/default.toml"))?;
    let calls = suite
        .query
        .into_iter()
        .map(|query| ("tokensave_context", json!({"task": query.task})))
        .chain(
            args.search_queries
                .iter()
                .map(|query| ("tokensave_search", json!({"query": query}))),
        );
    let iso = IsolatedEnv::new("balanced")?;
    let (mut client, _) = handshake(binary, project, &iso, None).await?;
    let mut rows = Vec::new();
    let mut medians = Vec::new();
    for (name, arguments) in calls {
        let params = json!({"name": name, "arguments": arguments});
        checked_request(&mut client, "tools/call", params.clone()).await?;
        let mut roundtrip = Vec::new();
        let mut handler = Vec::new();
        let mut result_bytes = 0;
        for _ in 0..args.query_runs {
            let started = Instant::now();
            let result = checked_request(&mut client, "tools/call", params.clone()).await?;
            roundtrip.push(milliseconds(started.elapsed()));
            result_bytes = result.to_string().len();
            if let Some(us) = result["_meta"]["duration_us"].as_f64() {
                handler.push(us / 1000.0);
            }
        }
        let latency = summary(&roundtrip)?;
        medians.push(
            latency["median"]
                .as_f64()
                .ok_or("expected numeric latency")?,
        );
        let mut row = json!({
            "tool": name,
            "arguments": arguments,
            "result_bytes": result_bytes,
            "roundtrip_latency_ms": latency,
        });
        if !handler.is_empty() {
            row["handler_latency_ms"] = summary(&handler)?;
        }
        rows.push(row);
    }
    client.close().await;
    Ok(json!({
        "queries": rows,
        "median_of_medians_ms": median(&medians).map(round_two),
    }))
}

fn summary(values: &[f64]) -> Result<Value> {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let count = sorted.len();
    let middle = median(&sorted).ok_or("no successful timings")?;
    let p95 = (0.95 * count as f64).round_ties_even() as usize;
    Ok(json!({
        "runs": count, "median": round_two(middle), "p95": round_two(sorted[p95.saturating_sub(1)]),
        "p95_reliable": count >= 20, "min": round_two(sorted[0]), "max": round_two(sorted[count - 1]),
    }))
}

fn round_two(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

fn directory_bytes(path: &Path) -> std::io::Result<u64> {
    let mut bytes = 0;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            bytes += directory_bytes(&entry.path())?;
        } else if kind.is_file() {
            bytes += entry.metadata()?.len();
        }
    }
    Ok(bytes)
}

pub(crate) fn milliseconds(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

fn write_json(path: &Path, data: &Value) -> Result<()> {
    fs::write(path, serde_json::to_string_pretty(data)? + "\n")?;
    Ok(())
}
