//! Latency, decisions and context size of the hooks that the Claude Code
//! plugin registers.
//!
//! The runner reads the hook commands from a pinned commit of
//! `tokensave-plugins` and starts them as Claude Code does: one process for
//! each event, with the event as JSON on stdin. Every hook runs with and
//! without an index, in a private home directory.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use clap::Args;
use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::time;

use crate::isolation::IsolatedEnv;
use crate::manifest::{file_sha256, BuildInfo, HardwareInfo};
use crate::process;
use crate::stats::{shuffle, Summary};

const SUITE: &str = include_str!("../benchmarks/plugin-hooks/suite.json");
/// The plugin's own limit for a hook.
const HOOK_DEADLINE: Duration = Duration::from_secs(30);
/// The program that the plugin names. The runner starts `--external-bin` for it.
const PLUGIN_PROGRAM: &str = "tokensave";
/// Stands for the checkout in the counted text, whose length must not depend on
/// the temporary directory.
const PROJECT_PLACEHOLDER: &str = "/project";
/// New histories for timing the first `Stop` hook.
const HISTORY_BUILDS: usize = 3;
/// Allowed error when answers are counted by their cost.
const MAX_COUNT_ERROR: f64 = 0.01;
/// Name of the process start that every hook includes.
const PROCESS_START: &str = "process-start";

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Args)]
pub struct PluginHooksArgs {
    #[arg(long = "external-bin")]
    binary: PathBuf,
    /// Directory with local clones named `tokensave-plugins` and as the projects.
    #[arg(long)]
    sources: Option<PathBuf>,
    /// Override the embedded suite.
    #[arg(long)]
    suite: Option<PathBuf>,
    /// Run only these projects.
    #[arg(long, num_args = 1..)]
    only: Vec<String>,
    #[arg(long, default_value_t = 3)]
    warmup: u32,
    /// The 95th percentile needs at least 20.
    #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u32).range(1..))]
    repetitions: u32,
    #[arg(long, default_value_t = 47)]
    seed: u64,
    /// Fail if a decision or the size of an added text differs from this report.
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
    plugin: Plugin,
    projects: BTreeMap<String, Project>,
    limits: Limits,
    tool_cases: Vec<ToolCase>,
    history: History,
}

#[derive(Deserialize)]
struct Plugin {
    url: String,
    commit: String,
    /// Path of the plugin's hook configuration.
    hooks: String,
}

#[derive(Deserialize)]
struct Project {
    url: String,
    commit: String,
    /// A function that the project defines.
    symbol: String,
    /// The main source directory.
    source: String,
    /// The extension of its source files.
    extension: String,
}

/// What a user would notice. Set after a first look at a few calls and before
/// the measurement.
#[derive(Deserialize)]
struct Limits {
    /// For a hook that runs before a tool call.
    tool_p95_ms: f64,
    /// For a hook that runs once for each prompt or answer.
    session_p95_ms: f64,
    context_bytes: usize,
}

#[derive(Deserialize)]
struct ToolCase {
    id: String,
    tool: String,
    input: Value,
    /// The expected decision in an indexed project.
    expected: Decision,
    /// A text that the added context must have.
    contains: Option<String>,
}

/// Claude Code sessions that the `Stop` hook reads.
#[derive(Deserialize)]
struct History {
    sessions: usize,
    lines: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum Decision {
    /// The tool call runs and the agent gets no text.
    Allow,
    /// The tool call runs and the agent gets a suggestion.
    Advise,
    /// The tool call is refused with a reason.
    Deny,
}

/// The hook commands of the plugin, by event.
struct Hooks(Value);

impl Hooks {
    fn parse(text: &str) -> Result<Self> {
        let config: Value = serde_json::from_str(text)?;
        if !config["hooks"].is_object() {
            return Err("the plugin's hook file has no hooks".into());
        }
        Ok(Self(config["hooks"].clone()))
    }

    /// Arguments of the command that Claude Code runs for `event`. `None` if the
    /// plugin has no hook for this tool.
    fn command(&self, event: &str, tool: Option<&str>) -> Result<Option<Vec<String>>> {
        let mut found = None;
        for group in self.0[event].as_array().into_iter().flatten() {
            if let (Some(matcher), Some(tool)) = (group["matcher"].as_str(), tool) {
                if !Regex::new(&format!("^(?:{matcher})$"))?.is_match(tool) {
                    continue;
                }
            }
            for hook in group["hooks"].as_array().into_iter().flatten() {
                if hook["command"] != PLUGIN_PROGRAM {
                    return Err(format!("{event} does not call {PLUGIN_PROGRAM}").into());
                }
                let args: Vec<String> = serde_json::from_value(hook["args"].clone())?;
                if found.replace(args).is_some() {
                    return Err(format!("{event} runs more than one hook").into());
                }
            }
        }
        Ok(found)
    }
}

/// What a hook told Claude Code.
#[derive(Debug, PartialEq, Eq)]
struct Answer {
    decision: Decision,
    /// The text that the model gets.
    context: String,
}

impl Answer {
    /// Fails for an answer that the hooks are not known to give, so that a new
    /// kind of answer does not count as silence.
    fn parse(stdout: &str) -> Result<Self> {
        let allow = Self {
            decision: Decision::Allow,
            context: String::new(),
        };
        if stdout.trim().is_empty() {
            return Ok(allow);
        }
        let value: Value = serde_json::from_str(stdout)?;
        if value == json!({"permission": "allow"}) {
            return Ok(allow);
        }
        let output = &value["hookSpecificOutput"];
        // Refusals repeat the reason in the fields that Cursor reads.
        let known_fields = value.as_object().is_some_and(|fields| {
            fields.iter().all(|(name, field)| match name.as_str() {
                "hookSpecificOutput" | "user_message" | "agent_message" => true,
                "permission" => *field == output["permissionDecision"],
                _ => false,
            })
        });
        let (decision, context) = match output["permissionDecision"].as_str() {
            Some("deny") => (Decision::Deny, &output["permissionDecisionReason"]),
            None if output["permissionDecision"].is_null() => {
                (Decision::Advise, &output["additionalContext"])
            }
            _ => return Err(format!("unknown answer {value}").into()),
        };
        match context.as_str() {
            Some(text) if known_fields && !text.is_empty() => Ok(Self {
                decision,
                context: text.to_owned(),
            }),
            _ => Err(format!("unknown answer {value}").into()),
        }
    }
}

/// One hook call that is repeated and timed.
struct Call {
    id: String,
    args: Vec<String>,
    event: Value,
    project: PathBuf,
    expected: Decision,
    contains: Option<String>,
}

#[derive(Default)]
struct Samples {
    times: Vec<Duration>,
    failures: Vec<String>,
    answer: Option<(Decision, usize)>,
}

pub async fn run(args: PluginHooksArgs) -> std::result::Result<bool, String> {
    execute(args).await.map_err(|error| error.to_string())
}

async fn execute(args: PluginHooksArgs) -> Result<bool> {
    let suite_text = match &args.suite {
        Some(path) => fs::read_to_string(path)?,
        None => SUITE.to_owned(),
    };
    let suite: Suite = serde_json::from_str(&suite_text)?;
    if args
        .only
        .iter()
        .any(|name| !suite.projects.contains_key(name))
    {
        return Err("--only names an unknown project".into());
    }
    let baseline: Option<Value> = match &args.baseline {
        Some(path) => Some(serde_json::from_slice(&fs::read(path)?)?),
        None => None,
    };
    let binary = args.binary.canonicalize()?;
    let iso = IsolatedEnv::new("balanced")?;
    let version = checked(&iso, iso.root(), &binary, &["--version"]).await?;
    let plugin = iso.root().join("plugin");
    let plugin_source = args
        .sources
        .as_ref()
        .map(|path| path.join("tokensave-plugins"));
    check_out(
        &iso,
        &plugin,
        plugin_source.as_deref(),
        &suite.plugin.url,
        &suite.plugin.commit,
    )
    .await?;
    let hooks = Hooks::parse(&fs::read_to_string(plugin.join(&suite.plugin.hooks))?)?;

    let mut projects = Map::new();
    for (name, project) in &suite.projects {
        if !args.only.is_empty() && !args.only.contains(name) {
            continue;
        }
        println!("Measuring the hooks in {name} at {}", project.commit);
        let source = args.sources.as_ref().map(|path| path.join(name));
        let report =
            run_project(&args, &suite, &hooks, &binary, project, source.as_deref()).await?;
        projects.insert(name.clone(), report);
    }
    let history = run_history(&args, &suite, &hooks, &binary).await?;

    let hardware = HardwareInfo::collect();
    let mut report = json!({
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
        "plugin_commit": suite.plugin.commit,
        "warmup": args.warmup,
        "repetitions": args.repetitions,
        "seed": args.seed,
        "limits": {"tool_p95_ms": suite.limits.tool_p95_ms,
            "session_p95_ms": suite.limits.session_p95_ms,
            "context_bytes": suite.limits.context_bytes},
        "projects": projects,
        "stop_with_history": history,
    });
    let mut problems = problems(&report, &suite.limits);
    // Timings depend on the machine, so only answers are compared with a baseline.
    let mut differences = Vec::new();
    if let Some(baseline) = &baseline {
        if baseline["suite_sha256"] != report["suite_sha256"] {
            return Err("the baseline has another suite".into());
        }
        differences = changed_answers(&baseline["projects"], &report["projects"]);
        for difference in &differences {
            eprintln!("differs from the baseline: {difference}");
        }
    }
    for problem in &problems {
        eprintln!("above a limit or wrong: {problem}");
    }
    problems.sort();
    report["problems"] = json!(problems);
    if let Some(parent) = args
        .output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    fs::write(&args.output, serde_json::to_string_pretty(&report)? + "\n")?;
    Ok(problems.is_empty() && differences.is_empty())
}

/// Replaces the placeholders of a case with the names of the project.
fn fill(value: &Value, project: &Project) -> Value {
    match value {
        Value::String(text) => text
            .replace("{symbol}", &project.symbol)
            .replace("{source}", &project.source)
            .replace("{extension}", &project.extension)
            .into(),
        Value::Object(fields) => fields
            .iter()
            .map(|(key, value)| (key.clone(), fill(value, project)))
            .collect::<Map<_, _>>()
            .into(),
        other => other.clone(),
    }
}

fn event(name: &str, project: &Path, fields: Value) -> Value {
    let mut event = json!({
        "session_id": "00000000-0000-4000-8000-000000000001",
        "transcript_path": project.join("no-transcript.jsonl"),
        "cwd": project,
        "hook_event_name": name,
    });
    if let (Some(event), Value::Object(fields)) = (event.as_object_mut(), fields) {
        event.extend(fields);
    }
    event
}

async fn run_project(
    args: &PluginHooksArgs,
    suite: &Suite,
    hooks: &Hooks,
    binary: &Path,
    project: &Project,
    source: Option<&Path>,
) -> Result<Value> {
    let iso = IsolatedEnv::new("balanced")?;
    // Canonical, because the hooks print the resolved path.
    let root = iso.root().canonicalize()?;
    let (indexed, plain) = (root.join("indexed"), root.join("plain"));
    check_out(&iso, &indexed, source, &project.url, &project.commit).await?;
    check_out(&iso, &plain, Some(&indexed), &project.url, &project.commit).await?;
    checked(&iso, &indexed, binary, &["init", "--no-git-hook"]).await?;

    let mut calls = Vec::new();
    for (state, directory) in [("indexed", &indexed), ("no_index", &plain)] {
        calls.push(Call {
            id: format!("{state}/{PROCESS_START}"),
            args: vec!["--version".to_owned()],
            event: Value::Null,
            project: directory.clone(),
            expected: Decision::Allow,
            contains: None,
        });
        for case in &suite.tool_cases {
            let hook = hooks.command("PreToolUse", Some(&case.tool))?;
            let has_index = state == "indexed";
            calls.push(Call {
                id: format!("{state}/{}", case.id),
                args: hook.ok_or_else(|| format!("the plugin has no hook for {}", case.tool))?,
                event: event(
                    "PreToolUse",
                    directory,
                    json!({"tool_name": case.tool, "tool_input": fill(&case.input, project)}),
                ),
                project: directory.clone(),
                expected: if has_index {
                    case.expected
                } else {
                    Decision::Allow
                },
                contains: case.contains.clone().filter(|_| has_index),
            });
        }
        for (id, name, fields) in [
            (
                "prompt",
                "UserPromptSubmit",
                json!({"prompt": "Explain the main module"}),
            ),
            (
                "stop-without-history",
                "Stop",
                json!({"stop_hook_active": false}),
            ),
        ] {
            let hook = hooks.command(name, None)?;
            calls.push(Call {
                id: format!("{state}/{id}"),
                args: hook.ok_or_else(|| format!("the plugin has no {name} hook"))?,
                event: event(name, directory, fields),
                project: directory.clone(),
                expected: Decision::Allow,
                contains: None,
            });
        }
    }

    let mut samples: Vec<Samples> = calls.iter().map(|_| Samples::default()).collect();
    for round in 0..args.warmup + args.repetitions {
        // A new order in each round spreads slow moments of the machine over all calls.
        let mut order: Vec<usize> = (0..calls.len()).collect();
        shuffle(&mut order, args.seed.wrapping_add(u64::from(round)));
        for index in order {
            let call = &calls[index];
            let checked = start_hook(&iso, binary, call)
                .await?
                .and_then(|(elapsed, output)| Ok((elapsed, check_answer(call, &output)?)));
            let sample = &mut samples[index];
            match checked {
                Ok((elapsed, answer)) => {
                    sample.answer = Some(answer);
                    if round >= args.warmup {
                        sample.times.push(elapsed);
                    }
                }
                Err(failure) => sample.failures.push(failure),
            }
        }
    }
    let mut states: BTreeMap<&str, Map<String, Value>> = BTreeMap::new();
    for (call, sample) in calls.iter().zip(&samples) {
        let (state, id) = call.id.split_once('/').ok_or("a call has no state")?;
        states
            .entry(state)
            .or_default()
            .insert(id.to_owned(), describe(sample, Some(call.expected)));
    }
    Ok(json!({"commit": project.commit, "states": states}))
}

/// Milliseconds, the answer and the failures of one call.
fn describe(sample: &Samples, expected: Option<Decision>) -> Value {
    let mut failures = sample.failures.clone();
    failures.dedup();
    let mut value = json!({
        "time": milliseconds(&sample.times),
        "failed_calls": sample.failures.len(),
        "failures": failures,
    });
    if let Some(expected) = expected {
        value["expected"] = json!(expected);
        value["decision"] = json!(sample.answer.map(|(decision, _)| decision));
        value["context_bytes"] = json!(sample.answer.map(|(_, bytes)| bytes));
    }
    value
}

/// `None` without samples, because a time of zero would look like a result.
pub(crate) fn milliseconds(times: &[Duration]) -> Option<Value> {
    if times.is_empty() {
        return None;
    }
    let summary = Summary::from_samples(times, 0);
    let ms = |microseconds: f64| (microseconds / 10.0).round() / 100.0;
    Some(json!({
        "samples": summary.samples,
        "p50_ms": ms(summary.p50_us),
        "p95_ms": summary.p95_reliable.then(|| ms(summary.p95_us)),
        "max_ms": ms(summary.max_us),
    }))
}

/// The decision and the size of the added text, or why the call does not count.
fn check_answer(call: &Call, output: &Output) -> std::result::Result<(Decision, usize), String> {
    if !output.status.success() {
        return Err(format!("exit status {:?}", output.status.code()));
    }
    if call.event.is_null() {
        return Ok((Decision::Allow, 0));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let answer = Answer::parse(&stdout).map_err(|error| format!("unreadable answer: {error}"))?;
    if answer.decision != call.expected {
        return Err(format!(
            "expected {:?}, got {:?}",
            call.expected, answer.decision
        ));
    }
    if let Some(text) = &call.contains {
        if !answer.context.contains(text.as_str()) {
            return Err(format!("the added text does not name {text}"));
        }
    }
    let project = call.project.to_string_lossy();
    let context = answer
        .context
        .replace(project.as_ref(), PROJECT_PLACEHOLDER);
    Ok((answer.decision, context.len()))
}

/// A home directory with stored sessions, after the first `Stop` hook ran.
struct SessionHistory {
    iso: IsolatedEnv,
    /// Holds the session files.
    directory: PathBuf,
    call: Call,
    bytes: usize,
    /// Time and reported cost of the first call, or why it failed.
    first_call: std::result::Result<(Duration, f64), String>,
}

impl SessionHistory {
    async fn new(suite: &Suite, hooks: &Hooks, binary: &Path) -> Result<Self> {
        let iso = IsolatedEnv::new("balanced")?;
        let project = iso.root().canonicalize()?.join("empty");
        fs::create_dir(&project)?;
        let directory = iso.home.join(".claude").join("projects").join("-project");
        fs::create_dir_all(&directory)?;
        let mut bytes = 0;
        for session in 0..suite.history.sessions {
            let mut text = String::new();
            for line in 0..suite.history.lines {
                text.push_str(&transcript_line(session, line));
            }
            bytes += text.len();
            fs::write(directory.join(format!("session-{session}.jsonl")), text)?;
        }
        let hook = hooks
            .command("Stop", None)?
            .ok_or("the plugin has no Stop hook")?;
        let call = Call {
            id: "stop".to_owned(),
            args: hook,
            event: event("Stop", &project, json!({"stop_hook_active": false})),
            project,
            expected: Decision::Allow,
            contains: None,
        };
        let first_call = stop_with_cost(&iso, binary, &call).await?;
        Ok(Self {
            iso,
            directory,
            call,
            bytes,
            first_call,
        })
    }
}

/// The `Stop` hook reads the sessions that Claude Code stored. The first call
/// reads all of them, and every later call follows one new answer.
async fn run_history(
    args: &PluginHooksArgs,
    suite: &Suite,
    hooks: &Hooks,
    binary: &Path,
) -> Result<Value> {
    let mut first_calls = Vec::new();
    for _ in 1..HISTORY_BUILDS {
        first_calls.push(SessionHistory::new(suite, hooks, binary).await?.first_call);
    }
    let history = SessionHistory::new(suite, hooks, binary).await?;
    // Without a complete first call, a later one would read old sessions too.
    let later_rounds = match history.first_call {
        Ok(_) => args.warmup + args.repetitions,
        Err(_) => 0,
    };
    first_calls.push(history.first_call);

    let mut sample = Samples::default();
    let mut answer_cost = None;
    for round in 0..later_rounds {
        let mut current = File::options()
            .append(true)
            .open(history.directory.join("session-0.jsonl"))?;
        let line = suite.history.lines + round as usize;
        current.write_all(transcript_line(0, line).as_bytes())?;
        drop(current);
        match stop_with_cost(&history.iso, binary, &history.call).await? {
            Ok((elapsed, cost)) => {
                answer_cost = Some(cost);
                if round >= args.warmup {
                    sample.times.push(elapsed);
                }
            }
            Err(failure) => sample.failures.push(failure),
        }
    }

    let answers = suite.history.sessions * suite.history.lines;
    let mut first_call_ms = Vec::new();
    for first_call in first_calls {
        let checked = first_call.and_then(|(elapsed, cost)| {
            let answer_cost = answer_cost.ok_or("no later call to compare the first one with")?;
            check_answers_read(cost, answer_cost, answers).map(|()| elapsed)
        });
        match checked {
            // Whole milliseconds, far below the differences between calls.
            Ok(elapsed) => first_call_ms.push(json!(elapsed.as_millis() as u64)),
            Err(failure) => sample.failures.push(format!("first call: {failure}")),
        }
    }
    let mut report = describe(&sample, None);
    report["sessions"] = json!(suite.history.sessions);
    report["answers"] = json!(answers);
    report["bytes"] = json!(history.bytes);
    report["first_call_ms"] = json!(first_call_ms);
    Ok(report)
}

/// Runs the `Stop` hook once. Returns its time and the cost that it reports for
/// the answers it read, or why the call does not count.
async fn stop_with_cost(
    iso: &IsolatedEnv,
    binary: &Path,
    call: &Call,
) -> Result<std::result::Result<(Duration, f64), String>> {
    Ok(match start_hook(iso, binary, call).await? {
        Err(failure) => Err(failure),
        Ok((elapsed, output)) => check_answer(call, &output).and_then(|_| {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let cost = reported_cost(&stderr).ok_or("no summary of new answers")?;
            Ok((elapsed, cost))
        }),
    })
}

/// The hook prints the cost of the answers that it read for the user.
fn reported_cost(stderr: &str) -> Option<f64> {
    let (_, rest) = stderr.split_once("Session: $")?;
    rest.split_whitespace().next()?.parse().ok()
}

/// All generated answers cost the same, so the total shows how many were read.
fn check_answers_read(
    total: f64,
    answer_cost: f64,
    expected: usize,
) -> std::result::Result<(), String> {
    let read = total / answer_cost;
    // The printed costs are rounded to cents.
    if (read / expected as f64 - 1.0).abs() <= MAX_COUNT_ERROR {
        Ok(())
    } else {
        Err(format!("read about {read:.0} of {expected} answers"))
    }
}

/// An assistant message as Claude Code stores it, with invented content.
fn transcript_line(session: usize, line: usize) -> String {
    let message = json!({
        "type": "assistant",
        "timestamp": format!("2026-12-{:02}T{:02}:{:02}:{:02}.000Z",
            1 + session % 20, line / 3600 % 24, line / 60 % 60, line % 60),
        "sessionId": format!("session-{session}"),
        "message": {
            "id": format!("msg_{session}_{line}"),
            "type": "message", "role": "assistant", "model": "claude-sonnet-5-6",
            "content": [
                {"type": "text", "text": "An invented answer of a plausible length. ".repeat(8)},
                {"type": "tool_use", "id": format!("toolu_{session}_{line}"), "name": "Read",
                 "input": {"file_path": "/project/src/lib.rs"}},
            ],
            // Large enough that the printed cost, in cents, is precise.
            "usage": {"input_tokens": 12, "output_tokens": 100_000,
                "cache_read_input_tokens": 42_000, "cache_creation_input_tokens": 900},
        },
    });
    format!("{message}\n")
}

/// Starts one hook and waits for it. The time covers the whole process. The inner
/// error is a hook that the plugin would have stopped.
async fn start_hook(
    iso: &IsolatedEnv,
    binary: &Path,
    call: &Call,
) -> Result<std::result::Result<(Duration, Output), String>> {
    let mut command = isolated(iso, &call.project, binary);
    command
        .args(&call.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let input = call.event.to_string();
    let started = Instant::now();
    let (mut child, _group) = process::spawn(command)?;
    let mut stdin = child.stdin.take().ok_or("the hook has no stdin")?;
    let finished = async {
        // A hook may exit without reading its event.
        let _ = stdin.write_all(input.as_bytes()).await;
        drop(stdin);
        child.wait_with_output().await
    };
    match time::timeout(HOOK_DEADLINE, finished).await {
        Ok(output) => Ok(Ok((started.elapsed(), output?))),
        Err(_) => Ok(Err("took longer than the plugin allows".to_owned())),
    }
}

/// A command that gets none of the caller's variables except `PATH`.
pub(crate) fn isolated(iso: &IsolatedEnv, cwd: &Path, program: &Path) -> Command {
    let mut command = Command::new(program);
    command.env_clear().current_dir(cwd);
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    iso.configure_command(&mut command);
    command
}

pub(crate) async fn checked(
    iso: &IsolatedEnv,
    cwd: &Path,
    program: &Path,
    args: &[&str],
) -> Result<String> {
    let mut command = isolated(iso, cwd, program);
    command.args(args);
    let output = process::output(command, process::STEP_DEADLINE).await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("{} {args:?} failed: {}", program.display(), stderr.trim()).into());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub(crate) async fn check_out(
    iso: &IsolatedEnv,
    directory: &Path,
    source: Option<&Path>,
    url: &str,
    commit: &str,
) -> Result<()> {
    if commit.len() != 40 || !commit.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("expected an exact 40-character commit SHA".into());
    }
    let source = match source {
        Some(path) => path.canonicalize()?.to_string_lossy().into_owned(),
        None => url.to_owned(),
    };
    fs::create_dir(directory)?;
    let git = Path::new("git");
    checked(iso, directory, git, &["init", "-q"]).await?;
    checked(
        iso,
        directory,
        git,
        &["fetch", "-q", "--depth=1", "--", &source, commit],
    )
    .await?;
    checked(iso, directory, git, &["checkout", "-q", "--detach", commit]).await?;
    Ok(())
}

/// Failed calls, and results above a limit.
fn problems(report: &Value, limits: &Limits) -> Vec<String> {
    let mut problems = Vec::new();
    let mut check = |name: String, case: &Value, limit: f64| {
        if case["failed_calls"] != 0 {
            problems.push(format!("{name}: {}", case["failures"]));
        }
        match case["time"]["p95_ms"].as_f64() {
            Some(p95) if p95 > limit => {
                problems.push(format!("{name}: p95 of {p95} ms, limit {limit} ms"));
            }
            _ => {}
        }
        match case["context_bytes"].as_u64() {
            Some(bytes) if bytes > limits.context_bytes as u64 => problems.push(format!(
                "{name}: {bytes} bytes of added text, limit {}",
                limits.context_bytes
            )),
            _ => {}
        }
    };
    for (project, state, id, case) in cases(&report["projects"]) {
        let limit = if id == "prompt" || id.starts_with("stop") {
            limits.session_p95_ms
        } else {
            limits.tool_p95_ms
        };
        check(format!("{project}/{state}/{id}"), case, limit);
    }
    check(
        "stop_with_history".to_owned(),
        &report["stop_with_history"],
        limits.session_p95_ms,
    );
    problems
}

/// Every case of a report with its project, state and name.
fn cases(projects: &Value) -> Vec<(&str, &str, &str, &Value)> {
    let mut list = Vec::new();
    for (project, report) in projects.as_object().into_iter().flatten() {
        for (state, cases) in report["states"].as_object().into_iter().flatten() {
            for (id, case) in cases.as_object().into_iter().flatten() {
                list.push((project.as_str(), state.as_str(), id.as_str(), case));
            }
        }
    }
    list
}

/// Cases of `current` whose answer is not the one in `baseline`.
fn changed_answers(baseline: &Value, current: &Value) -> Vec<String> {
    let mut changes = Vec::new();
    for (project, state, id, case) in cases(current) {
        let before = &baseline[project]["states"][state][id];
        for field in ["decision", "context_bytes", "failures"] {
            if before[field] != case[field] {
                changes.push(format!(
                    "{project}/{state}/{id}: {field} was {}, now {}",
                    before[field], case[field]
                ));
            }
        }
    }
    changes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn suite() -> Suite {
        serde_json::from_str(SUITE).unwrap()
    }

    #[test]
    fn suite_is_pinned_and_has_unique_cases() {
        let suite = suite();
        assert_eq!(suite.plugin.commit.len(), 40);
        assert!(suite
            .projects
            .values()
            .all(|project| project.commit.len() == 40));
        let mut ids: Vec<_> = suite.tool_cases.iter().map(|case| &case.id).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), suite.tool_cases.len());
        for project in suite.projects.values() {
            for case in &suite.tool_cases {
                let input = fill(&case.input, project).to_string();
                assert!(!input.contains("{symbol}") && !input.contains("{source}"));
                assert!(!input.contains("{extension}"));
                // Only a case that adds text can name what the text must have.
                assert_eq!(case.contains.is_some(), case.expected != Decision::Allow);
            }
        }
    }

    #[test]
    fn finds_the_command_for_an_event_and_tool() {
        let group = |matcher: &str, args: &str| json!({"matcher": matcher, "hooks": [{"command": "tokensave", "args": [args]}]});
        let hooks = |groups: Value| Hooks::parse(&json!({"hooks": groups}).to_string()).unwrap();
        let plugin = hooks(json!({"PreToolUse": [group("Grep|Bash", "pre")],
            "Stop": [{"hooks": [{"command": "tokensave", "args": ["stop"]}]}]}));
        let command = |event, tool| plugin.command(event, tool).unwrap();
        assert_eq!(
            command("PreToolUse", Some("Bash")),
            Some(vec!["pre".to_owned()])
        );
        assert_eq!(command("PreToolUse", Some("BashOutput")), None);
        assert_eq!(command("Stop", None), Some(vec!["stop".to_owned()]));
        assert_eq!(command("SessionStart", None), None);

        let twice = hooks(json!({"PreToolUse": [group("Grep", "a"), group("Gr.*", "b")]}));
        assert!(twice.command("PreToolUse", Some("Grep")).is_err());
        let other = hooks(json!({"Stop": [{"hooks": [{"command": "node", "args": []}]}]}));
        assert!(other.command("Stop", None).is_err());
        assert!(Hooks::parse("{}").is_err());
    }

    #[test]
    fn reads_the_three_kinds_of_answers() {
        let parse = |text: &str| Answer::parse(text).unwrap();
        assert_eq!(parse("").decision, Decision::Allow);
        assert_eq!(parse(r#"{"permission":"allow"}"#).decision, Decision::Allow);
        let advice = parse(r#"{"hookSpecificOutput":{"additionalContext":"use x"}}"#);
        assert_eq!(
            (advice.decision, advice.context.as_str()),
            (Decision::Advise, "use x")
        );
        let refusal = parse(
            r#"{"permission":"deny","user_message":"no","agent_message":"no","hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"deny","permissionDecisionReason":"no"}}"#,
        );
        assert_eq!(
            (refusal.decision, refusal.context.as_str()),
            (Decision::Deny, "no")
        );
        for unknown in [
            "not JSON",
            r#"{"decision":"block","reason":"x"}"#,
            r#"{"continue":false}"#,
            r#"{"hookSpecificOutput":{"permissionDecision":"ask"}}"#,
            r#"{"hookSpecificOutput":{"additionalContext":""}}"#,
            r#"{"permission":"allow","hookSpecificOutput":{"permissionDecision":"deny","permissionDecisionReason":"no"}}"#,
            r#"{"continue":false,"hookSpecificOutput":{"additionalContext":"x"}}"#,
        ] {
            assert!(Answer::parse(unknown).is_err(), "{unknown}");
        }
    }

    #[test]
    fn counts_the_answers_by_their_cost() {
        let summary = "\u{1b}[36mSession: $90000.12 spent | 0 saved | 0% efficiency\u{1b}[0m\n";
        assert_eq!(reported_cost(summary), Some(90_000.12));
        assert_eq!(reported_cost("nothing new"), None);
        assert!(check_answers_read(90_000.12, 1.5, 60_000).is_ok());
        assert!(check_answers_read(300.0, 1.5, 60_000).is_err());
    }

    #[test]
    fn finds_problems_and_changed_answers() {
        let report = |decision: &str, bytes: u64, p95: f64, failed: u64| {
            json!({"projects": {"p": {"states": {"indexed": {"grep": {
                "time": {"p95_ms": p95}, "decision": decision, "context_bytes": bytes,
                "failed_calls": failed, "failures": []}}}}},
                "stop_with_history": {"time": {"p95_ms": 1.0}, "failed_calls": 0}})
        };
        let limits = Limits {
            tool_p95_ms: 50.0,
            session_p95_ms: 500.0,
            context_bytes: 100,
        };
        let good = report("deny", 90, 10.0, 0);
        assert!(problems(&good, &limits).is_empty());
        assert_eq!(problems(&report("deny", 101, 51.0, 1), &limits).len(), 3);
        let mut failed_stop = good.clone();
        failed_stop["stop_with_history"]["failed_calls"] = json!(1);
        assert_eq!(problems(&failed_stop, &limits).len(), 1);
        let changes = |other: &Value| changed_answers(&good["projects"], &other["projects"]).len();
        // A slower call is no change of the answer.
        assert_eq!(changes(&report("deny", 90, 99.0, 0)), 0);
        assert_eq!(changes(&report("allow", 0, 10.0, 0)), 2);
    }

    #[test]
    fn times_are_absent_without_samples() {
        assert_eq!(milliseconds(&[]), None);
        let few = milliseconds(&[Duration::from_millis(2); 3]).unwrap();
        assert_eq!(
            (few["p50_ms"].as_f64(), few["p95_ms"].is_null()),
            (Some(2.0), true)
        );
    }
}
