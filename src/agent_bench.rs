//! Held-out paired agent pilot. Trial worktrees, agent homes and graders live
//! in separate temporary directories.

mod aggregate;
#[cfg(all(test, target_os = "linux"))]
mod codex_control;
#[cfg(all(test, target_os = "linux"))]
mod escape_controls;
mod exposure;
#[cfg(target_os = "linux")]
mod first_process;
mod footprint;
mod grader;
mod inference;
mod instructions;
#[cfg(all(test, target_os = "linux"))]
mod leak_controls;
mod releases;
mod sandbox;
mod skill;
#[cfg(all(test, target_os = "linux"))]
mod stop_controls;
mod summary;
mod task;
mod trace;
mod trajectories;
mod tree;

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt};
use tokio::task::JoinHandle;

use crate::isolation::IsolatedEnv;
use crate::manifest::{BuildInfo, HardwareInfo};
use crate::process;
#[cfg(not(target_os = "linux"))]
use sandbox::first_process;
use sandbox::{Confinement, Sandbox};
use skill::Skill;
use task::{Check, Task, TaskId};
use trace::{ToolCheck, Trace};

const TREATMENT_MISMATCH: &str = "mcp_treatment_mismatch";
/// The grader, the API or the session's setup failed for a reason unrelated to
/// the arm.
const HARNESS_ERROR: &str = "harness_error";

/// Most bytes of Claude Code's stderr kept to explain a failed session.
const MAX_STDERR_BYTES: usize = 4096;
/// How long to wait for the rest of stderr after the session ends.
const STDERR_GRACE: Duration = Duration::from_millis(500);

type PilotResult<T> = Result<T, Box<dyn std::error::Error>>;

#[derive(Subcommand)]
pub enum AgentCommand {
    /// Print the pinned task, run order and budget without starting the agent.
    Plan(PlanOptions),
    /// Fetch the pinned task, then run and grade the selected arms.
    Run {
        #[command(flatten)]
        plan: PlanOptions,
        /// Local Git mirror or URL for the pinned task repository.
        /// Defaults to the task's upstream repository.
        #[arg(long)]
        repo_source: Option<String>,
        #[arg(long, default_value = "tokensave")]
        tokensave: PathBuf,
        #[arg(long, default_value = "claude")]
        claude: PathBuf,
        #[arg(long, default_value = "rustc")]
        rustc: PathBuf,
        /// Cargo used to grade tasks with Cargo tests.
        #[arg(long, default_value = "cargo")]
        cargo: PathBuf,
        /// Time limit in seconds for each agent call and guided rules installation.
        #[arg(long, default_value_t = 900, value_parser = clap::value_parser!(u64).range(1..))]
        timeout_seconds: u64,
        /// Defaults to the task's turn limit.
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        max_turns: Option<u64>,
        /// Stop before any agent call unless Claude Code reports this version.
        #[arg(long, value_name = "VERSION")]
        expect_claude_version: Option<String>,
        /// Run even if the system cannot keep agents and graded code inside their
        /// trial. The manifest then says that the run had no sandbox.
        #[arg(long)]
        allow_unsandboxed: bool,
        /// New JSONL file for the manifest and trial records.
        #[arg(long)]
        out: PathBuf,
    },
    /// Summarize completed pairs and cost per successful task as JSON.
    Report {
        #[arg(long)]
        input: PathBuf,
    },
    /// Summarize every published run, without pooling them.
    Summary {
        /// JSON list of the record files, each with its kind, notes and exclusions.
        #[arg(long)]
        runs: PathBuf,
        #[arg(long, value_enum, default_value_t = SummaryFormat::Markdown)]
        format: SummaryFormat,
    },
    /// Compare the tool sequences of every published run, from its trial records.
    Trajectories {
        /// JSON list of the record files, each with its kind, notes and exclusions.
        #[arg(long)]
        runs: PathBuf,
        #[arg(long, value_enum, default_value_t = SummaryFormat::Markdown)]
        format: SummaryFormat,
    },
    /// Assess paired cost and correctness against fixed margins. Starts no agent.
    Inference {
        /// Complete list of runs in the comparison family.
        #[arg(long)]
        runs: PathBuf,
        #[arg(long, value_enum, default_value_t = SummaryFormat::Markdown)]
        format: SummaryFormat,
    },
    /// Calculate the mix of tasks in `AGGREGATE.md`. Starts no agent.
    Aggregate {
        /// JSON list of the record files, each with its kind, notes and exclusions.
        #[arg(long)]
        runs: PathBuf,
        /// The runs of the mix, one for each task.
        #[arg(long)]
        mix: PathBuf,
        #[arg(long, value_enum, default_value_t = SummaryFormat::Markdown)]
        format: SummaryFormat,
    },
    /// Compare TokenSave releases from the published records, with cost thresholds
    /// from the variation in earlier runs. Starts no agent.
    Releases {
        /// JSON list of the record files, each with its kind, notes and exclusions.
        #[arg(long)]
        runs: PathBuf,
        #[arg(long, value_enum, default_value_t = SummaryFormat::Markdown)]
        format: SummaryFormat,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum SummaryFormat {
    Markdown,
    Json,
}

#[derive(Args, Serialize)]
pub struct PlanOptions {
    /// Pinned task to run in every arm.
    #[arg(long, value_enum, default_value_t = TaskId::BuildLockPackageFields)]
    task: TaskId,
    /// Add an arm with the rules text that `tokensave install` writes for Claude Code.
    #[arg(long)]
    guided: bool,
    /// Compare only two arms: the rules text that `tokensave install` writes, and
    /// the text in this file.
    #[arg(long, value_name = "FILE", conflicts_with = "guided")]
    #[serde(skip)]
    compare_rules: Option<PathBuf>,
    /// Add an arm with this skill (a `SKILL.md` file) and the TokenSave tools.
    /// Every arm then has the `Skill` tool, so that only the skill differs.
    #[arg(long, value_name = "FILE", conflicts_with_all = ["guided", "compare_rules"])]
    #[serde(skip)]
    skill: Option<PathBuf>,
    /// Compare the release from `--tokensave` with this previous release. Runs three
    /// arms: native tools, and each release with the rules text that it installs.
    #[arg(long, value_name = "BINARY", conflicts_with_all = ["guided", "compare_rules", "skill"])]
    #[serde(skip)]
    previous_tokensave: Option<PathBuf>,
    /// Run only these arms, as a comma-separated list of at least two.
    #[arg(long, value_enum, value_delimiter = ',',
        conflicts_with_all = ["guided", "compare_rules", "previous_tokensave"])]
    #[serde(skip_serializing_if = "Option::is_none")]
    arms: Option<Vec<Arm>>,
    #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u32).range(1..=1000))]
    repetitions: u32,
    #[arg(long, default_value_t = 948)]
    seed: u64,
    /// Defaults to the task's limit per agent call.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..=100_000))]
    trial_budget_cents: Option<u64>,
    /// Defaults to three repetitions and the preflight at the task's limit.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    total_budget_cents: Option<u64>,
    /// Model for every agent call, including the preflight.
    #[arg(long, value_enum, default_value_t = Model::Haiku45)]
    model: Model,
}

/// A pinned model. Every session must report exactly this model.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
enum Model {
    /// `claude-haiku-4-5-20251001`
    #[default]
    #[value(name = "haiku-4-5")]
    #[serde(rename = "haiku-4-5")]
    Haiku45,
    /// `claude-sonnet-5-6`
    #[value(name = "sonnet-5-6")]
    #[serde(rename = "sonnet-5-6")]
    Sonnet56,
}

impl Model {
    fn id(self) -> &'static str {
        match self {
            Self::Haiku45 => "claude-haiku-4-5-20251001",
            Self::Sonnet56 => "claude-sonnet-5-6",
        }
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Ord, PartialOrd, Serialize, Deserialize, clap::ValueEnum,
)]
#[serde(rename_all = "snake_case")]
#[value(rename_all = "snake_case")]
enum Arm {
    Baseline,
    Tokensave,
    /// TokenSave plus the rules text that `tokensave install` writes.
    TokensaveGuided,
    /// TokenSave plus the rules text from `--compare-rules`.
    #[value(skip)]
    TokensaveCandidate,
    /// TokenSave plus the skill from `--skill`.
    TokensaveSkill,
    /// The release from `--previous-tokensave` plus the rules text that it installs.
    #[value(skip)]
    TokensavePrevious,
    /// No TokenSave. The repository's instructions are one large `AGENTS.md`.
    #[value(skip)]
    MonolithicInstructions,
    /// No TokenSave. The same instructions are split into files for each kind of work.
    #[value(skip)]
    SplitInstructions,
}

impl Arm {
    fn indexed(self) -> bool {
        !matches!(
            self,
            Self::Baseline | Self::MonolithicInstructions | Self::SplitInstructions
        )
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct Trial {
    repetition: u32,
    arm: Arm,
}

impl PlanOptions {
    fn arms(&self) -> Vec<Arm> {
        if self.instructions().is_some() {
            return vec![Arm::MonolithicInstructions, Arm::SplitInstructions];
        }
        if self.compare_rules.is_some() {
            return vec![Arm::TokensaveGuided, Arm::TokensaveCandidate];
        }
        if self.previous_tokensave.is_some() {
            return vec![Arm::Baseline, Arm::TokensaveGuided, Arm::TokensavePrevious];
        }
        if let Some(selected) = &self.arms {
            // The order on the command line must not change the schedule.
            let mut arms = selected.clone();
            arms.sort_unstable();
            arms.dedup();
            return arms;
        }
        let mut arms = vec![Arm::Baseline, Arm::Tokensave];
        if self.guided {
            arms.push(Arm::TokensaveGuided);
        }
        if self.skill.is_some() {
            arms.push(Arm::TokensaveSkill);
        }
        arms
    }

    /// Set for the tasks that compare two versions of a repository's instructions.
    fn instructions(&self) -> Option<instructions::Kind> {
        match self.task.task().check {
            Check::Instructions(kind) => Some(kind),
            _ => None,
        }
    }

    /// Agent calls that check the setup before the trials. Each version of the
    /// instructions needs its own.
    fn preflights(&self) -> u64 {
        if self.instructions().is_some() {
            self.arms().len() as u64
        } else {
            1
        }
    }

    /// Three repetitions of every arm and the preflight.
    fn default_total(&self) -> u64 {
        let trials = 3 * self.arms().len() as u64;
        self.task.task().trial_budget_cents * (trials + self.preflights())
    }

    /// Fills unset limits from the task so that output records the values used.
    fn resolve(mut self) -> Self {
        self.trial_budget_cents = Some(self.trial_budget());
        self.total_budget_cents = Some(self.total_budget());
        self
    }

    fn trial_budget(&self) -> u64 {
        self.trial_budget_cents
            .unwrap_or(self.task.task().trial_budget_cents)
    }

    fn total_budget(&self) -> u64 {
        self.total_budget_cents
            .unwrap_or_else(|| self.default_total())
    }

    fn schedule(&self) -> PilotResult<(Vec<Trial>, u64)> {
        if self.arms().len() < 2 {
            return Err("--arms needs at least two different arms".into());
        }
        if self.skill.is_some() != self.arms().contains(&Arm::TokensaveSkill) {
            return Err("--skill and the arm tokensave_skill need each other".into());
        }
        if self.instructions().is_some()
            && (self.guided
                || self.compare_rules.is_some()
                || self.skill.is_some()
                || self.previous_tokensave.is_some()
                || self.arms.is_some())
        {
            return Err("a task that compares instructions has its own two arms".into());
        }
        let trials = u64::from(self.repetitions) * self.arms().len() as u64;
        let reserved = (trials + self.preflights()) * self.trial_budget();
        if reserved > self.total_budget() {
            return Err(format!(
                "plan reserves {reserved} cents including preflight, above the total budget"
            )
            .into());
        }
        let mut reps: Vec<_> = (0..self.repetitions).collect();
        crate::stats::shuffle(&mut reps, self.seed);
        let schedule = reps
            .into_iter()
            .enumerate()
            .flat_map(|(position, repetition)| {
                let mut arms = self.arms();
                let shift =
                    if self.arms().len() > 2 || self.compare_rules.is_some() || self.arms.is_some()
                    {
                        // Advance by scheduled position, not by repetition ID, so that
                        // every arm takes each position once per full rotation.
                        let count = arms.len() as u64;
                        (self.seed % count + position as u64) % count
                    } else {
                        (self.seed ^ u64::from(repetition)) & 1
                    };
                arms.rotate_left(shift as usize);
                arms.into_iter().map(move |arm| Trial { repetition, arm })
            })
            .collect();
        Ok((schedule, reserved))
    }
}

pub async fn dispatch(command: AgentCommand) -> Result<(), String> {
    execute(command).await.map_err(|error| error.to_string())
}

async fn execute(command: AgentCommand) -> PilotResult<()> {
    match command {
        AgentCommand::Plan(options) => {
            let options = options.resolve();
            let (schedule, reserved) = options.schedule()?;
            let task = options.task.task();
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "model": options.model.id(), "task": task.id, "repository": task.repository,
                    "revision": task.revision,
                    "prompt_sha256": hex::encode(Sha256::digest(task.prompt)),
                    "options": options, "max_turns": task.max_turns,
                    "reserved_cents": reserved, "trials": schedule,
                }))?
            );
        }
        AgentCommand::Run {
            plan,
            repo_source,
            tokensave,
            claude,
            rustc,
            cargo,
            timeout_seconds,
            max_turns,
            expect_claude_version,
            allow_unsandboxed,
            out,
        } => {
            let plan = plan.resolve();
            let task = plan.task.task();
            let pilot = Pilot {
                plan,
                task,
                repo_source: repo_source.unwrap_or_else(|| task.repository.to_owned()),
                tokensave,
                claude,
                rustc,
                cargo,
                timeout_seconds,
                max_turns: max_turns.unwrap_or(task.max_turns),
                expect_claude_version,
                confinement: Confinement::select(allow_unsandboxed)?,
                out,
            };
            run(pilot, &Login::from_env()?).await?;
        }
        AgentCommand::Report { input } => {
            println!("{}", serde_json::to_string_pretty(&report(&input)?)?);
        }
        AgentCommand::Summary { runs, format } => {
            let summary = summary::summarize(&runs)?;
            match format {
                SummaryFormat::Markdown => print!("{}", summary.markdown()?),
                SummaryFormat::Json => println!("{}", serde_json::to_string_pretty(&summary)?),
            }
        }
        AgentCommand::Aggregate { runs, mix, format } => {
            let report = aggregate::analyze(&runs, &mix)?;
            match format {
                SummaryFormat::Markdown => print!("{}", report.markdown()?),
                SummaryFormat::Json => println!("{}", serde_json::to_string_pretty(&report)?),
            }
        }
        AgentCommand::Inference { runs, format } => {
            let report = inference::analyze(&runs)?;
            match format {
                SummaryFormat::Markdown => print!("{}", report.markdown()?),
                SummaryFormat::Json => println!("{}", serde_json::to_string_pretty(&report)?),
            }
        }
        AgentCommand::Trajectories { runs, format } => {
            let report = trajectories::compare(&runs)?;
            match format {
                SummaryFormat::Markdown => print!("{}", report.markdown()?),
                SummaryFormat::Json => println!("{}", serde_json::to_string_pretty(&report)?),
            }
        }
        AgentCommand::Releases { runs, format } => {
            let releases = releases::compare(&runs)?;
            match format {
                SummaryFormat::Markdown => print!("{}", releases.markdown()?),
                SummaryFormat::Json => println!("{}", serde_json::to_string_pretty(&releases)?),
            }
        }
    }
    Ok(())
}

struct Pilot {
    plan: PlanOptions,
    task: &'static Task,
    repo_source: String,
    tokensave: PathBuf,
    claude: PathBuf,
    rustc: PathBuf,
    cargo: PathBuf,
    timeout_seconds: u64,
    max_turns: u64,
    expect_claude_version: Option<String>,
    confinement: Confinement,
    out: PathBuf,
}

impl Pilot {
    /// The sandbox of an agent session: its trial, Claude Code and, in the arms
    /// that have it, TokenSave.
    fn agent_sandbox(&self, env: &IsolatedEnv, cwd: &Path, tokensave: Option<&Path>) -> Sandbox {
        let sandbox = Sandbox::new(self.confinement, env, cwd)
            .network()
            .read(&self.claude);
        match tokensave {
            Some(program) => sandbox.read(program),
            None => sandbox,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Record {
    trial: Trial,
    outcome: String,
    index_ms: Option<u128>,
    charged_cents: u64,
    /// Set for tasks graded on the final answer. Holds counts only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    answer_score: Option<grader::AnswerScore>,
    /// Set for tasks graded with Cargo when the tests ran. Holds counts and
    /// names of the task's own tests only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    test_score: Option<grader::TestScore>,
    /// Set for tasks that compare instructions, when the agent left a result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rule_score: Option<instructions::RuleScore>,
    metrics: Trace,
}

impl Record {
    fn has_treatment_mismatch(&self) -> bool {
        self.outcome == TREATMENT_MISMATCH
            || self.metrics.treatment_matches(self.trial.arm) == Some(false)
    }
}

fn isolated(program: impl AsRef<OsStr>, env: &IsolatedEnv, cwd: &Path) -> Command {
    let mut command = Command::new(program);
    command.env_clear().current_dir(cwd);
    for key in ["PATH", "SystemRoot", "COMSPEC", "PATHEXT", "RUSTUP_HOME"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    // Rustup-backed rustc still needs to locate the installed toolchain after
    // switching the child HOME. The directory is used only to run rustc.
    if std::env::var_os("RUSTUP_HOME").is_none() {
        if let Some(home) = std::env::home_dir() {
            command.env("RUSTUP_HOME", home.join(".rustup"));
        }
    }
    env.configure_command(&mut command);
    command
        .env("TMPDIR", env.root())
        .env("TMP", env.root())
        .env("TEMP", env.root())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null());
    command
}

fn git(env: &IsolatedEnv, cwd: &Path, args: &[&OsStr]) -> PilotResult<Vec<u8>> {
    let output = isolated("git", env, cwd).args(args).output()?;
    git_output(output, &args[0].to_string_lossy())
}

fn git_output(output: Output, subcommand: &str) -> PilotResult<Vec<u8>> {
    if !output.status.success() {
        return Err(format!(
            "git {subcommand} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )
        .into());
    }
    Ok(output.stdout)
}

fn git_args(env: &IsolatedEnv, cwd: &Path, args: &[&str]) -> PilotResult<Vec<u8>> {
    git(env, cwd, &args.iter().map(OsStr::new).collect::<Vec<_>>())
}

fn checkout(env: &IsolatedEnv, cwd: &Path, source: &OsStr, revision: &str) -> PilotResult<()> {
    git_args(env, cwd, &["init", "-q"])?;
    git(
        env,
        cwd,
        &[
            OsStr::new("fetch"),
            OsStr::new("--depth=1"),
            OsStr::new("--"),
            source,
            OsStr::new(revision),
        ],
    )?;
    git_args(env, cwd, &["checkout", "--detach", "-q", "FETCH_HEAD"])?;
    let actual = git_args(env, cwd, &["rev-parse", "HEAD"])?;
    if String::from_utf8_lossy(&actual).trim() != revision {
        return Err("checkout did not match the pinned commit".into());
    }
    Ok(())
}

/// Checks out the snapshot for an agent. Git records where it fetched from, and
/// that directory belongs to the runner, so those records are removed. Fails if
/// the repository holds any other commit or borrows objects from another one.
fn trial_checkout(env: &IsolatedEnv, cwd: &Path, source: &Path, revision: &str) -> PilotResult<()> {
    checkout(env, cwd, source.as_os_str(), revision)?;
    let git = cwd.join(".git");
    fs::remove_file(git.join("FETCH_HEAD"))?;
    if git.join("logs").exists() {
        fs::remove_dir_all(git.join("logs"))?;
    }
    let objects = git_args(
        env,
        cwd,
        &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objecttype)",
        ],
    )?;
    let commits = String::from_utf8_lossy(&objects)
        .lines()
        .filter(|kind| *kind == "commit")
        .count();
    if commits != 1 || git.join("objects/info/alternates").exists() {
        return Err("the trial checkout holds more than the snapshot commit".into());
    }
    Ok(())
}

/// The repository of a trial as it was before the session. Git runs programs
/// that a repository's settings name and works on other directories that they
/// name, so the runner never uses the repository that a session could change.
struct Baseline {
    git: TempDir,
    revision: String,
    confinement: Confinement,
}

impl Baseline {
    /// Copies the repository of a checkout. Call this before the session starts.
    fn keep(cwd: &Path, revision: &str, confinement: Confinement) -> PilotResult<Self> {
        let git = TempDir::with_prefix("tokensave-agent-baseline-")?;
        tree::copy(&cwd.join(".git"), git.path())?;
        Ok(Self {
            git,
            revision: revision.to_owned(),
            confinement,
        })
    }

    /// Compares the checkout with this repository. Git reads files that the
    /// session wrote, so it runs in a sandbox too.
    fn git(&self, env: &IsolatedEnv, cwd: &Path, args: &[&str]) -> PilotResult<Vec<u8>> {
        let sandbox = Sandbox::new(self.confinement, env, cwd).read(self.git.path());
        let mut command = sandbox.command("git", env, cwd);
        command
            .args(args)
            .env("GIT_DIR", self.git.path())
            .env("GIT_WORK_TREE", cwd)
            .env("GIT_OPTIONAL_LOCKS", "0");
        git_output(sandbox.output_now(command)?, args[0])
    }
}

/// Stops the run if the pinned revision already holds the held-out tests or the
/// expected answer, for example because the evaluation was added to it.
fn check_revision(
    env: &IsolatedEnv,
    source: &Path,
    revision: &str,
    task: &Task,
) -> PilotResult<()> {
    let evidence = grader::evidence(&task.check);
    if evidence.is_empty() {
        return Ok(());
    }
    let mut command = isolated("git", env, source);
    command.args(["grep", "-I", "-l", "-F"]);
    for text in &evidence {
        command.args(["-e", text]);
    }
    let output = command.arg(revision).output()?;
    match output.status.code() {
        // Nothing found.
        Some(1) => Ok(()),
        Some(0) => Err(format!(
            "the pinned revision holds held-out tests or expected answers: {}",
            String::from_utf8_lossy(&output.stdout).trim()
        )
        .into()),
        _ => Err(format!(
            "git grep failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )
        .into()),
    }
}

/// Checks the sandbox of an agent session with one real file of each kind that
/// a session must not read. Runs before any call that costs money.
async fn check_sandbox(
    pilot: &Pilot,
    setup: &IsolatedEnv,
    source: &Path,
    revision: &str,
    held_out: Option<PathBuf>,
) -> PilotResult<Vec<&'static str>> {
    if pilot.confinement == Confinement::Off {
        eprintln!("warning: agents and graded code are not confined to their trial");
        return Ok(Vec::new());
    }
    let env = IsolatedEnv::new("balanced")?;
    let trial = TempDir::with_prefix("tokensave-agent-trial-")?;
    trial_checkout(setup, trial.path(), source, revision)?;
    let mut foreign = vec![
        ("the task's source repository", source.join(".git/HEAD")),
        (
            "another session's home",
            setup.home.join(".tokensave/config.toml"),
        ),
        ("the runner with the answers", std::env::current_exe()?),
        (
            "the runner's environment",
            format!("/proc/{}/environ", std::process::id()).into(),
        ),
    ];
    foreign.extend(held_out.map(|path| ("the held-out tests", path)));
    let own = trial.path().join(".git/HEAD");
    let sandbox = pilot.agent_sandbox(&env, trial.path(), Some(&pilot.tokensave));
    sandbox.verify(&env, trial.path(), &own, &foreign).await?;
    let indexed = pilot.plan.arms().into_iter().any(Arm::indexed);
    let programs = [Some(&pilot.claude), indexed.then_some(&pilot.tokensave)];
    for program in programs.into_iter().flatten() {
        let mut command = sandbox.command(program, &env, trial.path());
        command.arg("--version");
        if !grader::passes(&sandbox, command).await? {
            return Err(format!("{} does not start in the sandbox", program.display()).into());
        }
    }
    Ok(foreign.into_iter().map(|(name, _)| name).collect())
}

fn snapshot(env: &IsolatedEnv, cwd: &Path) -> PilotResult<String> {
    for file in ["AGENTS.md", "CLAUDE.md", "CLAUDE.local.md"] {
        match fs::remove_file(cwd.join(file)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    start_history(env, cwd)?;
    commit(env, cwd)
}

/// Replaces the upstream history with an empty one. Also removes the
/// repository's agent settings and hooks, which could change what the agent does.
fn start_history(env: &IsolatedEnv, cwd: &Path) -> PilotResult<()> {
    if cwd.join(".claude").exists() {
        fs::remove_dir_all(cwd.join(".claude"))?;
    }
    fs::remove_dir_all(cwd.join(".git"))?;
    git_args(env, cwd, &["init", "-q"])?;
    Ok(())
}

/// Commits every file and returns the commit.
fn commit(env: &IsolatedEnv, cwd: &Path) -> PilotResult<String> {
    git_args(env, cwd, &["add", "-A"])?;
    let mut command = isolated("git", env, cwd);
    let result = command
        .args([
            "-c",
            "user.name=TokenSave Benchmark",
            "-c",
            "user.email=benchmark@example.invalid",
            "commit",
            "-qm",
            "Agent pilot snapshot",
        ])
        .env("GIT_AUTHOR_DATE", "2000-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00Z")
        .output()?;
    if !result.status.success() {
        return Err(format!(
            "create trial snapshot: {}",
            String::from_utf8_lossy(&result.stderr)
        )
        .into());
    }
    Ok(
        String::from_utf8(git_args(env, cwd, &["rev-parse", "HEAD"])?)?
            .trim()
            .to_owned(),
    )
}

/// Reads the candidate rules text. An empty file would silently remove the rules.
fn read_rules(path: &Path) -> PilotResult<String> {
    let rules = fs::read_to_string(path)
        .map_err(|error| format!("cannot read rules file {}: {error}", path.display()))?;
    if rules.trim().is_empty() {
        return Err(format!("rules file is empty: {}", path.display()).into());
    }
    Ok(rules)
}

/// Returns the rules text the TokenSave binary installs for Claude Code. The
/// install runs in a disposable home and changes no real configuration.
async fn install_rules(tokensave: &Path, timeout: Duration) -> PilotResult<String> {
    let env = IsolatedEnv::new("balanced")?;
    let cwd = TempDir::with_prefix("tokensave-agent-rules-")?;
    fs::create_dir_all(env.home.join(".claude"))?;
    let mut command = tokio::process::Command::from(isolated(tokensave, &env, cwd.path()));
    command
        .args(["install", "--agent", "claude", "--git-hook", "no"])
        .kill_on_drop(true);
    let output = tokio::time::timeout(timeout, command.output())
        .await
        .map_err(|_| "timed out installing TokenSave rules for Claude Code")??;
    if !output.status.success() {
        return Err(format!(
            "tokensave install failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )
        .into());
    }
    let rules = fs::read_to_string(env.home.join(".claude/rules/tokensave.md"))
        .map_err(|error| format!("tokensave install wrote no Claude Code rules: {error}"))?;
    if rules.trim().is_empty() {
        return Err("tokensave install wrote empty Claude Code rules".into());
    }
    Ok(rules)
}

fn write_record(file: &mut File, record: &impl Serialize) -> PilotResult<()> {
    let mut line = serde_json::to_vec(record)?;
    line.push(b'\n');
    file.write_all(&line)?;
    file.flush()?;
    Ok(())
}

fn version(program: &Path, env: &IsolatedEnv, cwd: &Path) -> PilotResult<String> {
    let result = isolated(program, env, cwd).arg("--version").output()?;
    if !result.status.success() {
        return Err(format!("{} --version failed", program.display()).into());
    }
    Ok(String::from_utf8(result.stdout)?.trim().to_owned())
}

/// Follows the link that a self-updating program is started through, so that an
/// update during the run does not change the version under test.
fn pinned(program: &Path) -> PathBuf {
    let found = if program.components().count() > 1 {
        Some(program.to_owned())
    } else {
        std::env::var_os("PATH").and_then(|path| {
            std::env::split_paths(&path)
                .map(|directory| directory.join(program))
                .find(|candidate| candidate.is_file())
        })
    };
    found
        .and_then(|path| path.canonicalize().ok())
        .unwrap_or_else(|| program.to_owned())
}

/// SHA-256 of a program. Two builds can report the same version.
fn program_sha256(program: &Path) -> PilotResult<String> {
    let mut file = File::open(program)
        .map_err(|error| format!("cannot read {}: {error}", program.display()))?;
    let mut hasher = Sha256::new();
    let mut chunk = vec![0; 1 << 16];
    while let count @ 1.. = file.read(&mut chunk)? {
        hasher.update(&chunk[..count]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Compares `2.1.354` with output such as `2.1.354 (Claude Code)`.
fn check_claude_version(expected: Option<&str>, reported: &str) -> PilotResult<()> {
    match expected {
        Some(expected) if reported.split_whitespace().next() != Some(expected) => {
            Err(format!("expected Claude Code {expected}, found {reported}").into())
        }
        _ => Ok(()),
    }
}

/// Checks the version that a session itself reported, because an updater can
/// replace the program after the check at startup. Also checks that the
/// session used the requested model, so that a substituted model stops the
/// run. A session that finished must report its model. One that failed
/// before reporting a model is judged by its outcome.
fn check_session_version(expected: Option<&str>, model: Model, trace: &Trace) -> PilotResult<()> {
    check_claude_version(
        expected,
        trace.claude_version.as_deref().unwrap_or("no version"),
    )?;
    match trace.model.as_deref() {
        Some(reported) if reported != model.id() => Err(format!(
            "the session reported model {reported}, expected {}",
            model.id()
        )
        .into()),
        None if trace.finished() => Err(format!(
            "the session finished without reporting a model, expected {}",
            model.id()
        )
        .into()),
        _ => Ok(()),
    }
}

/// Credential for the agent session. Either kind works with an isolated home.
struct Login {
    variable: &'static str,
    value: OsString,
}

impl Login {
    const API_KEY: &'static str = "ANTHROPIC_API_KEY";
    const TOKEN: &'static str = "CLAUDE_CODE_OAUTH_TOKEN";

    fn from_env() -> PilotResult<Self> {
        [Self::API_KEY, Self::TOKEN]
            .into_iter()
            .find_map(|variable| {
                std::env::var_os(variable)
                    .filter(|value| !value.is_empty())
                    .map(|value| Self { variable, value })
            })
            .ok_or_else(|| {
                "set ANTHROPIC_API_KEY, or CLAUDE_CODE_OAUTH_TOKEN from `claude setup-token`, \
                 for the isolated agent session"
                    .into()
            })
    }

    /// `--bare` accepts only an API key.
    fn bare(&self) -> bool {
        self.variable == Self::API_KEY
    }

    /// Removes the credential from text that is shown to the operator.
    fn redact(&self, text: &str) -> String {
        text.replace(self.value.to_string_lossy().as_ref(), "[login]")
    }
}

fn index_error(output: &Output) -> Box<dyn std::error::Error> {
    let stderr = String::from_utf8_lossy(&output.stderr);
    format!("TokenSave index preparation failed: {}", stderr.trim()).into()
}

/// Measures the TokenSave server on an indexed copy of the task, in the sandbox
/// of a session. This also shows that the server works there, at no cost.
async fn server_footprint(
    pilot: &Pilot,
    tokensave: &Path,
    setup: &IsolatedEnv,
    source: &Path,
    revision: &str,
) -> PilotResult<Value> {
    let env = IsolatedEnv::new("balanced")?;
    let directory = TempDir::with_prefix("tokensave-agent-footprint-")?;
    let cwd = directory.path();
    checkout(setup, cwd, source.as_os_str(), revision)?;
    let mut init = isolated(tokensave, &env, cwd);
    init.args(["init", "--no-git-hook"]);
    let indexed = process::output(init, process::STEP_DEADLINE).await?;
    if !indexed.status.success() {
        return Err(index_error(&indexed));
    }
    let sandbox = pilot.agent_sandbox(&env, cwd, Some(tokensave));
    let mut server = sandbox.command(tokensave, &env, cwd);
    server
        .arg("serve")
        .env("TOKENSAVE_CAVEMAN_COMPATIBILITY", "0");
    footprint::measure(
        &sandbox,
        server,
        Duration::from_secs(pilot.timeout_seconds),
        pilot.task.mcp_allowed,
        pilot.task.mcp_denied,
    )
    .await
    .map_err(|error| {
        format!("the TokenSave server failed the check before the run: {error}").into()
    })
}

/// The release that the candidate is compared with.
struct PreviousRelease {
    program: PathBuf,
    version: String,
    sha256: String,
    rules: String,
    footprint: Value,
}

impl PreviousRelease {
    async fn prepare(
        pilot: &Pilot,
        program: &Path,
        candidate_sha256: &str,
        setup: &IsolatedEnv,
        source: &Path,
        revision: &str,
    ) -> PilotResult<Self> {
        let program = pinned(&std::path::absolute(program)?);
        let sha256 = program_sha256(&program)?;
        if sha256 == candidate_sha256 {
            return Err("--tokensave and --previous-tokensave are the same program".into());
        }
        let timeout = Duration::from_secs(pilot.timeout_seconds);
        Ok(Self {
            version: version(&program, setup, source)?,
            rules: install_rules(&program, timeout).await?,
            footprint: server_footprint(pilot, &program, setup, source, revision).await?,
            program,
            sha256,
        })
    }

    fn manifest(&self) -> Value {
        json!({
            "version": self.version, "sha256": self.sha256,
            "rules": rules_manifest("tokensave install --agent claude", &self.rules),
            "footprint": self.footprint,
        })
    }
}

fn rules_manifest(source: &str, text: &str) -> Value {
    json!({
        "source": source,
        "delivery": "--append-system-prompt",
        "bytes": text.len(), "sha256": hex::encode(Sha256::digest(text)),
    })
}

async fn run(mut pilot: Pilot, login: &Login) -> PilotResult<()> {
    let (schedule, reserved) = pilot.plan.schedule()?;
    let task = pilot.task;
    if pilot.plan.instructions().is_some() && login.bare() {
        return Err(
            "instruction tasks need CLAUDE_CODE_OAUTH_TOKEN, because an API key uses --bare, \
             which does not load CLAUDE.md"
                .into(),
        );
    }
    let skill = pilot.plan.skill.as_deref().map(Skill::read).transpose()?;
    if skill.is_some() && login.bare() {
        return Err(
            "--skill needs CLAUDE_CODE_OAUTH_TOKEN, because an API key uses --bare, which \
                    does not list skills for the model"
                .into(),
        );
    }
    let candidate_rules = pilot
        .plan
        .compare_rules
        .as_deref()
        .map(read_rules)
        .transpose()?;
    for path in [
        &mut pilot.tokensave,
        &mut pilot.claude,
        &mut pilot.rustc,
        &mut pilot.cargo,
    ] {
        if path.components().count() > 1 {
            *path = std::path::absolute(&*path)?;
        }
    }
    if Path::new(&pilot.repo_source).exists() {
        pilot.repo_source = Path::new(&pilot.repo_source)
            .canonicalize()?
            .to_string_lossy()
            .into_owned();
    }
    let source = TempDir::with_prefix("tokensave-agent-source-")?;
    let setup = IsolatedEnv::new("balanced")?;
    pilot.claude = pinned(&pilot.claude);
    pilot.tokensave = pinned(&pilot.tokensave);
    let claude_version = version(&pilot.claude, &setup, source.path())?;
    check_claude_version(pilot.expect_claude_version.as_deref(), &claude_version)?;
    let tokensave_version = version(&pilot.tokensave, &setup, source.path())?;
    let claude_sha256 = program_sha256(&pilot.claude)?;
    let tokensave_sha256 = program_sha256(&pilot.tokensave)?;
    let grader_rustc = version(&pilot.rustc, &setup, source.path())?;
    if pilot.out.exists() {
        return Err(format!("result file already exists: {}", pilot.out.display()).into());
    }
    checkout(
        &setup,
        source.path(),
        OsStr::new(&pilot.repo_source),
        task.revision,
    )?;
    let versions = match pilot.plan.instructions() {
        Some(kind) => {
            let earlier = TempDir::with_prefix("tokensave-agent-earlier-")?;
            checkout(
                &setup,
                earlier.path(),
                OsStr::new(&pilot.repo_source),
                instructions::MONOLITHIC_REVISION,
            )?;
            start_history(&setup, source.path())?;
            Some(instructions::Versions::prepare(
                &setup,
                source.path(),
                earlier.path(),
                kind,
            )?)
        }
        None => None,
    };
    let snapshot_revision = match &versions {
        Some(versions) => versions.commit(Arm::SplitInstructions)?.to_owned(),
        None => snapshot(&setup, source.path())?,
    };
    check_revision(&setup, source.path(), &snapshot_revision, task)?;
    if matches!(
        task.check,
        Check::Patch | Check::Instructions(instructions::Kind::Module)
    ) {
        grader::check_rustc(&pilot.rustc, pilot.confinement).await?;
    }
    let cargo_grader = match &task.check {
        Check::CargoTests(tests) => {
            eprintln!("building the grader and checking it against the unpatched revision");
            Some(
                grader::CargoGrader::prepare(
                    tests,
                    &pilot.cargo,
                    source.path(),
                    &snapshot_revision,
                    pilot.confinement,
                )
                .await?,
            )
        }
        _ => None,
    };
    let test_grader = match &task.check {
        Check::TestWriting(spec) => {
            eprintln!(
                "building the grader and checking the reference test with and without the fix"
            );
            Some(
                grader::TestGrader::prepare(
                    spec,
                    &pilot.cargo,
                    source.path(),
                    &snapshot_revision,
                    pilot.confinement,
                )
                .await?,
            )
        }
        _ => None,
    };
    let rules = if pilot.plan.arms().contains(&Arm::TokensaveGuided) {
        let timeout = Duration::from_secs(pilot.timeout_seconds);
        Some(install_rules(&pilot.tokensave, timeout).await?)
    } else {
        None
    };
    let footprint = if pilot.plan.arms().into_iter().any(Arm::indexed) {
        Some(
            server_footprint(
                &pilot,
                &pilot.tokensave,
                &setup,
                source.path(),
                &snapshot_revision,
            )
            .await?,
        )
    } else {
        None
    };
    let previous = match &pilot.plan.previous_tokensave {
        Some(program) => Some(
            PreviousRelease::prepare(
                &pilot,
                program,
                &tokensave_sha256,
                &setup,
                source.path(),
                &snapshot_revision,
            )
            .await?,
        ),
        None => None,
    };
    let held_out = cargo_grader
        .as_ref()
        .map(grader::CargoGrader::held_out_file);
    let blocked =
        check_sandbox(&pilot, &setup, source.path(), &snapshot_revision, held_out).await?;
    let mut out = File::options()
        .write(true)
        .create_new(true)
        .open(&pilot.out)?;
    write_record(
        &mut out,
        &json!({
            "schema": "tokensave-agent-pilot/1", "task": task.id,
            "repository": task.repository, "revision": task.revision,
            "snapshot_revision": snapshot_revision, "requested_model": pilot.plan.model.id(),
            "prompt_sha256": hex::encode(Sha256::digest(task.prompt)),
            "claude_version": claude_version, "tokensave_version": tokensave_version,
            "claude_sha256": claude_sha256, "tokensave_sha256": tokensave_sha256,
            // Older records lack this key. Their agents could read other paths.
            "file_access": "checkout only",
            // Older records lack this key too. Their TokenSave servers could open
            // other indexed projects.
            "sandbox": pilot.confinement.name(), "sandbox_blocks": blocked,
            "grader_rustc": grader_rustc, "build": BuildInfo::current(), "hardware": HardwareInfo::collect(),
            "plan": pilot.plan, "reserved_cents": reserved, "trials": schedule,
            "guided_rules": rules
                .as_ref()
                .map(|text| rules_manifest("tokensave install --agent claude", text)),
            "candidate_rules": candidate_rules
                .as_ref()
                .map(|text| rules_manifest("--compare-rules", text)),
            "previous_release": previous.as_ref().map(PreviousRelease::manifest),
            "skill": skill.as_ref().map(Skill::manifest),
            "instructions": versions.as_ref().map(instructions::Versions::manifest),
            "tokensave_footprint": footprint,
            "login": login.variable, "bare": login.bare(),
            "index_condition": "fresh index before each treatment trial",
            "max_turns": pilot.max_turns, "timeout_seconds": pilot.timeout_seconds,
        }),
    )?;

    let expected_version = pilot.expect_claude_version.as_deref();
    let mut charged = 0_u64;
    let preflight_arms = if versions.is_some() {
        pilot.plan.arms().into_iter().map(Some).collect()
    } else {
        vec![None]
    };
    for arm in preflight_arms {
        let env = IsolatedEnv::new("balanced")?;
        let checkout_dir = TempDir::with_prefix("tokensave-agent-preflight-")?;
        let revision = arm_commit(versions.as_ref(), arm, &snapshot_revision)?;
        trial_checkout(&setup, checkout_dir.path(), source.path(), revision)?;
        let session = Session {
            preflight: true,
            instructions: arm.is_some(),
            ..Default::default()
        };
        let preflight = run_agent(&pilot, &env, checkout_dir.path(), login, session).await?;
        charged = charged.saturating_add(preflight.charge(pilot.plan.trial_budget()));
        let problem = preflight_problem(&preflight, arm).map(|text| login.redact(&text));
        write_record(
            &mut out,
            &preflight_record(&preflight, arm, problem.is_none(), charged),
        )?;
        if let Some(problem) = problem {
            return Err(format!("preflight failed: {problem}").into());
        }
        check_session_version(expected_version, pilot.plan.model, &preflight)?;
    }
    let mut tool_check = ToolCheck::default();
    for trial in schedule {
        if pilot.plan.total_budget().saturating_sub(charged) < pilot.plan.trial_budget() {
            return Err(
                "stopped at the estimated spend limit; completed records are in the output file"
                    .into(),
            );
        }
        let env = IsolatedEnv::new("balanced")?;
        let checkout_dir = TempDir::with_prefix("tokensave-agent-trial-")?;
        let cwd = checkout_dir.path();
        let revision = arm_commit(versions.as_ref(), Some(trial.arm), &snapshot_revision)?;
        trial_checkout(&setup, cwd, source.path(), revision)?;
        let baseline = Baseline::keep(cwd, revision, pilot.confinement)?;
        let release = match (trial.arm, &previous) {
            (arm, _) if !arm.indexed() => None,
            (Arm::TokensavePrevious, Some(previous)) => {
                Some((previous.program.as_path(), &previous.sha256))
            }
            (Arm::TokensavePrevious, None) => return Err("missing previous release".into()),
            _ => Some((pilot.tokensave.as_path(), &tokensave_sha256)),
        };
        let index_ms = if let Some((program, sha256)) = release {
            if program_sha256(program)? != *sha256 {
                return Err(
                    "the TokenSave binary changed during the run; completed records are in \
                     the output file"
                        .into(),
                );
            }
            let started = Instant::now();
            let mut init = isolated(program, &env, cwd);
            init.args(["init", "--no-git-hook"]);
            let output = process::output(init, process::STEP_DEADLINE).await?;
            if !output.status.success() {
                return Err(index_error(&output));
            }
            Some(started.elapsed().as_millis())
        } else {
            None
        };
        let arm_rules = match trial.arm {
            Arm::Baseline
            | Arm::Tokensave
            | Arm::TokensaveSkill
            | Arm::MonolithicInstructions
            | Arm::SplitInstructions => None,
            Arm::TokensaveGuided => rules.as_deref(),
            Arm::TokensaveCandidate => candidate_rules.as_deref(),
            Arm::TokensavePrevious => previous.as_ref().map(|release| release.rules.as_str()),
        };
        let session = Session {
            tokensave: release.map(|(program, _)| program),
            preflight: false,
            rules: arm_rules,
            skills_enabled: skill.is_some(),
            skill: skill.as_ref().filter(|_| trial.arm == Arm::TokensaveSkill),
            instructions: versions.is_some(),
        };
        let metrics = run_agent(&pilot, &env, cwd, login, session).await?;
        charged = charged.saturating_add(metrics.charge(pilot.plan.trial_budget()));
        let mut answer_score = None;
        let mut test_score = None;
        let mut rule_score = None;
        let version_check = check_session_version(expected_version, pilot.plan.model, &metrics);
        let service_error = metrics.service_error();
        let broken_tools = tool_check.observe(trial.arm, &metrics);
        let failure = (!metrics.finished()).then(|| login.redact(&metrics.failure_message()));
        let outcome = if version_check.is_err() || service_error || broken_tools.is_some() {
            HARNESS_ERROR
        } else if !metrics.finished() {
            "agent_failed"
        } else if metrics.treatment_matches(trial.arm) != Some(true) {
            TREATMENT_MISMATCH
        } else {
            match task.check {
                Check::Patch => {
                    grader::grade(cwd, &setup, &baseline, &pilot.rustc, pilot.confinement).await?
                }
                Check::Answer(expected) => {
                    let (outcome, score) =
                        grader::grade_answer(cwd, &setup, &baseline, &metrics.answer, expected)?;
                    answer_score = score;
                    outcome
                }
                Check::CargoTests(_) => {
                    let grader = cargo_grader.as_ref().ok_or("missing Cargo grader")?;
                    let (outcome, score) = grader.grade(cwd, &setup, &baseline).await?;
                    test_score = score;
                    outcome
                }
                Check::TestWriting(_) => {
                    let grader = test_grader.as_ref().ok_or("missing test grader")?;
                    let (outcome, score) = grader.grade(cwd, &setup, &baseline).await?;
                    test_score = score;
                    outcome
                }
                Check::Instructions(kind) => {
                    let (outcome, score) = instructions::grade(
                        kind,
                        cwd,
                        &setup,
                        &baseline,
                        &pilot.rustc,
                        pilot.confinement,
                    )
                    .await?;
                    rule_score = score;
                    outcome
                }
            }
        };
        write_record(
            &mut out,
            &Record {
                trial,
                outcome: outcome.into(),
                index_ms,
                charged_cents: charged,
                answer_score,
                test_score,
                rule_score,
                metrics,
            },
        )?;
        let detail = failure
            .as_ref()
            .map(|reason| format!(": {reason}"))
            .unwrap_or_default();
        eprintln!(
            "repetition {} {:?}: {outcome}{detail}",
            trial.repetition, trial.arm
        );
        if service_error {
            return Err(format!(
                "stopped because the API failed{detail}. Completed records are in the output file"
            )
            .into());
        }
        version_check?;
        if let Some(source) = broken_tools {
            return Err(format!(
                "stopped because every {source} tool call failed in the {:?} trials so far. \
                 Completed records are in the output file",
                trial.arm
            )
            .into());
        }
        if outcome == HARNESS_ERROR {
            return Err(
                "grader failed on the unpatched revision; check free space in the temporary \
                 directory. Completed records are in the output file"
                    .into(),
            );
        }
    }
    if charged > pilot.plan.total_budget() {
        return Err("reported estimated spend exceeded the total budget".into());
    }
    Ok(())
}

/// The commit that `arm` works on. Only versions of the instructions differ by arm.
fn arm_commit<'a>(
    versions: Option<&'a instructions::Versions>,
    arm: Option<Arm>,
    snapshot: &'a str,
) -> PilotResult<&'a str> {
    match (versions, arm) {
        (Some(versions), Some(arm)) => versions.commit(arm),
        _ => Ok(snapshot),
    }
}

/// Why the preflight does not allow trials to start, or `None` if it does.
/// `arm` is set if its instructions must be loaded.
fn preflight_problem(preflight: &Trace, arm: Option<Arm>) -> Option<String> {
    if !preflight.finished() {
        return Some(preflight.failure_message());
    }
    let loaded = arm.and_then(|arm| instructions::heading_problem(arm, preflight.answer.trim()));
    if loaded.is_some() {
        loaded
    } else if arm.is_none() && preflight.answer.trim() != "NONE" {
        Some(format!(
            "expected the answer NONE, which means that no instructions were loaded. \
             Check managed settings. The agent answered: {}",
            preflight.answer.trim()
        ))
    } else if preflight.treatment_matches(Arm::Baseline) != Some(true) {
        Some("TokenSave was available without being configured, or no session started".into())
    } else if preflight.has_skills() {
        Some("the session loaded skills although they are disabled".into())
    } else {
        None
    }
}

/// The preflight's line in the result file. Holds no message text.
fn preflight_record(
    preflight: &Trace,
    arm: Option<Arm>,
    verified: bool,
    charged_cents: u64,
) -> Value {
    let mut record = json!({"preflight_verified": verified, "charged_cents": charged_cents});
    if let Some(arm) = arm {
        record["arm"] = json!(arm);
        record["first_context_tokens"] = json!(preflight.first_context_tokens());
    }
    if let Some(failure) = &preflight.failure {
        record["failure"] = json!(failure);
    }
    let retries = preflight.api_retries();
    if !retries.is_empty() {
        record["api_retries"] = json!(retries);
    }
    record
}

/// Drains the agent's stderr and keeps its start in memory. It never reaches
/// the disk, because it can hold account details.
struct StderrReader {
    kept: Arc<Mutex<Vec<u8>>>,
    task: JoinHandle<()>,
}

impl StderrReader {
    fn spawn(mut stderr: impl AsyncRead + Unpin + Send + 'static) -> Self {
        let kept = Arc::new(Mutex::new(Vec::new()));
        let shared = Arc::clone(&kept);
        let task = tokio::spawn(async move {
            let mut chunk = [0; 1024];
            // Keep reading past the limit so that the agent never blocks.
            while let Ok(count @ 1..) = stderr.read(&mut chunk).await {
                let mut kept = shared.lock().unwrap_or_else(PoisonError::into_inner);
                let room = MAX_STDERR_BYTES - kept.len();
                kept.extend_from_slice(&chunk[..count.min(room)]);
            }
        });
        Self { kept, task }
    }

    /// Returns the kept text without the login value. A child process that
    /// outlives the agent can hold the pipe open, so the wait is limited.
    async fn finish(mut self, login: &Login) -> String {
        if tokio::time::timeout(STDERR_GRACE, &mut self.task)
            .await
            .is_err()
        {
            self.task.abort();
        }
        let kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        let mut text = login.redact(&String::from_utf8_lossy(&kept));
        if kept.len() == MAX_STDERR_BYTES {
            // The limit may have cut a login value short.
            let mut end = text.len().saturating_sub(login.value.len());
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            text.truncate(end);
        }
        text
    }
}

async fn run_agent(
    pilot: &Pilot,
    env: &IsolatedEnv,
    cwd: &Path,
    login: &Login,
    session: Session<'_>,
) -> PilotResult<Trace> {
    let Session {
        tokensave,
        preflight,
        rules,
        skills_enabled,
        skill,
        instructions,
    } = session;
    let config = env.root().join("mcp.json");
    let servers = if let Some(tokensave) = tokensave {
        json!({"tokensave": {"type": "stdio", "command": tokensave, "args": ["serve"], "env": {
            "TOKENSAVE_CAVEMAN_COMPATIBILITY": "0", "ANTHROPIC_API_KEY": "",
            "CLAUDE_CODE_OAUTH_TOKEN": ""
        }}})
    } else {
        json!({})
    };
    fs::write(
        &config,
        serde_json::to_vec(&json!({"mcpServers": servers}))?,
    )?;
    let prompt = if preflight && instructions {
        instructions::PREFLIGHT_PROMPT
    } else if preflight {
        "List the headings of any rules, CLAUDE.md, AGENTS.md or memory files loaded into your context. If there are none reply exactly NONE. Use no tools."
    } else {
        pilot.task.prompt
    };
    let mut tools = if preflight { "" } else { pilot.task.tools }.to_owned();
    if skills_enabled {
        tools.push_str(",Skill");
    }
    let budget = format!(
        "{}.{:02}",
        pilot.plan.trial_budget() / 100,
        pilot.plan.trial_budget() % 100
    );
    let turns = if preflight { 1 } else { pilot.max_turns }.to_string();
    let login_value = login.value.to_str().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} must be valid UTF-8", login.variable),
        )
    })?;
    let sandbox = pilot.agent_sandbox(env, cwd, tokensave);
    let mut command = sandbox.command(&pilot.claude, env, cwd);
    command
        // Names a directory of the operator that a session does not need.
        .env_remove("RUSTUP_HOME")
        .env("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1")
        .env("DISABLE_AUTOUPDATER", "1")
        .env("CLAUDE_CONFIG_DIR", env.root().join("claude"))
        .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
        .env("CLAUDE_CODE_DISABLE_OFFICIAL_MARKETPLACE_AUTOINSTALL", "1")
        .args([
            "-p",
            prompt,
            "--setting-sources",
            if instructions { "project" } else { "" },
            "--no-session-persistence",
            "--model",
            pilot.plan.model.id(),
            "--strict-mcp-config",
            "--mcp-config",
        ])
        .arg(&config)
        .args([
            "--output-format",
            "stream-json",
            "--verbose",
            "--max-budget-usd",
            &budget,
            "--max-turns",
            &turns,
            "--permission-mode",
            "acceptEdits",
            "--tools",
            &tools,
            "--allowedTools",
        ])
        .args(ALLOWED_BUILT_IN_TOOLS)
        .args(pilot.task.mcp_allowed);
    if skills_enabled {
        // After `--allowedTools`, which takes every following value.
        command
            .arg("Skill")
            .env("CLAUDE_CODE_DISABLE_BUNDLED_SKILLS", "1");
    } else {
        command.arg("--disable-slash-commands");
    }
    if !instructions {
        command.env("CLAUDE_CODE_DISABLE_CLAUDE_MDS", "1");
    }
    if let Some(skill) = skill {
        command
            .arg("--plugin-dir")
            .arg(skill.write_plugin(env.root())?);
    }
    if login.bare() {
        command.arg("--bare");
    }
    if !pilot.task.mcp_denied.is_empty() {
        command.arg("--disallowedTools").args(pilot.task.mcp_denied);
    }
    if let Some(rules) = rules {
        command.args(["--append-system-prompt", rules]);
    }
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let started = Instant::now();
    let (mut child, mut running) = sandbox.spawn_with_secrets(
        command,
        &[(login.variable, login_value)],
        first_process::StdioConfig::CAPTURED,
    )?;
    let stderr = StderrReader::spawn(child.stderr.take().ok_or("missing agent stderr")?);
    let mut lines =
        tokio::io::BufReader::new(child.stdout.take().ok_or("missing agent stdout")?).lines();
    let mut trace = Trace::default();
    let result = tokio::time::timeout(Duration::from_secs(pilot.timeout_seconds), async {
        while let Some(line) = lines.next_line().await? {
            if let Ok(event) = serde_json::from_str::<Value>(&line) {
                trace.observe(event, started.elapsed().as_millis());
            }
        }
        child.wait().await
    })
    .await;
    match result {
        Ok(status) => trace.exit_ok = status?.success(),
        Err(_) => trace.timed_out = true,
    }
    trace.wall_ms = started.elapsed().as_millis();
    // Nothing of this session may run during the grading or the next trial.
    running.stop()?;
    trace.stderr = stderr.finish(login).await;
    trace.mark_native_follow_up();
    Ok(trace)
}

/// Built-in tools that never ask for permission. The file tools are left out
/// on purpose: Claude Code then allows them inside the checkout and refuses
/// every other path, such as the grader's directory with the held-out tests.
const ALLOWED_BUILT_IN_TOOLS: [&str; 1] = ["ToolSearch"];

/// What one agent session gets besides the task.
#[derive(Default)]
struct Session<'a> {
    /// The TokenSave program that serves the checkout, if the arm has one.
    tokensave: Option<&'a Path>,
    preflight: bool,
    rules: Option<&'a str>,
    /// Offers the `Skill` tool. The same in every arm of a run.
    skills_enabled: bool,
    skill: Option<&'a Skill>,
    /// Loads the `CLAUDE.md` of the checkout, as for any user.
    instructions: bool,
}

/// Trials by repetition and arm.
type Records = BTreeMap<u32, BTreeMap<Arm, Record>>;

/// Reads a result file into its manifest, preflight record and trials.
fn read_records(input: &Path) -> PilotResult<(Value, Option<Value>, Records)> {
    let mut lines = io::BufReader::new(File::open(input)?).lines();
    let manifest: Value = serde_json::from_str(&lines.next().ok_or("missing manifest")??)?;
    if manifest["schema"] != "tokensave-agent-pilot/1" {
        return Err("unrecognized agent result schema".into());
    }
    let mut records = Records::new();
    let mut preflight = None;
    for line in lines {
        let value: Value = serde_json::from_str(&line?)?;
        if value.get("preflight_verified").is_some() {
            // Runs that compare instructions have one for each arm.
            preflight = Some(match preflight.take() {
                None => value,
                Some(Value::Array(mut earlier)) => {
                    earlier.push(value);
                    earlier.into()
                }
                Some(earlier) => json!([earlier, value]),
            });
            continue;
        }
        let mut record: Record = serde_json::from_value(value)?;
        // Older traces marked call order. Recover result order from their events.
        record.metrics.mark_native_follow_up();
        if records
            .entry(record.trial.repetition)
            .or_default()
            .insert(record.trial.arm, record)
            .is_some()
        {
            return Err("duplicate arm in a trial pair".into());
        }
    }
    Ok((manifest, preflight, records))
}

fn report(input: &Path) -> PilotResult<Value> {
    let (manifest, preflight, records) = read_records(input)?;
    let compares_rules = manifest["candidate_rules"].is_object();
    let compares_instructions = manifest["instructions"].is_object();
    // Null unless the run used `--arms`.
    let selected: Option<Vec<Arm>> = serde_json::from_value(manifest["plan"]["arms"].clone())?;
    let mut summaries = BTreeMap::new();
    for arm in [
        Arm::Baseline,
        Arm::Tokensave,
        Arm::TokensaveGuided,
        Arm::TokensaveCandidate,
        Arm::TokensaveSkill,
        Arm::TokensavePrevious,
        Arm::MonolithicInstructions,
        Arm::SplitInstructions,
    ] {
        let (errors, trials): (Vec<_>, Vec<_>) = records
            .values()
            .filter_map(|pair| pair.get(&arm))
            .partition(|record| record.outcome == HARNESS_ERROR);
        let optional = compares_rules
            || compares_instructions
            || selected.is_some()
            || !matches!(arm, Arm::Baseline | Arm::Tokensave);
        if optional && trials.is_empty() && errors.is_empty() {
            continue;
        }
        let successes = trials.iter().filter(|r| r.outcome == "pass").count();
        let cost: Option<f64> = trials.iter().map(|r| r.metrics.cost_usd).sum();
        let mut outcomes = BTreeMap::new();
        for record in &trials {
            *outcomes.entry(&record.outcome).or_insert(0_u64) += 1;
        }
        let mut summary = json!({
            "trials": trials.len(), "successes": successes,
            "outcomes": outcomes, "harness_errors": errors.len(),
            "cost_per_success_usd": cost.filter(|_| successes > 0).map(|total| total / successes as f64),
            "tokensave_adoption": trials.iter().filter(|r| r.metrics.tokensave_calls > 0).count(),
        });
        if arm == Arm::TokensaveSkill {
            summary["skill"] = trace::skill_use(trials.iter().map(|record| &record.metrics));
        }
        if compares_instructions {
            summary["instructions"] = instructions::use_of_rules(&trials);
        }
        summaries.insert(arm, summary);
    }
    let (pairs, paired_summary) = compare(&records, Arm::Baseline, Arm::Tokensave);
    let mut result = json!({"manifest": &manifest, "preflight": preflight, "arms": summaries,
        "complete_pairs": pairs, "records": records, "paired_summary": paired_summary});
    if compares_rules {
        // The rules text is the only difference.
        let (pairs, summary) = compare(&records, Arm::TokensaveGuided, Arm::TokensaveCandidate);
        result["rules_comparison"] = json!({"complete_pairs": pairs, "paired_summary": summary});
    } else if selected.as_ref().map_or_else(
        || {
            records
                .values()
                .any(|arms| arms.contains_key(&Arm::TokensaveGuided))
        },
        |arms| arms.contains(&Arm::TokensaveGuided),
    ) {
        // Against `tokensave`, the rules text is the only difference.
        let against = |reference| {
            let (pairs, summary) = compare(&records, reference, Arm::TokensaveGuided);
            json!({"complete_pairs": pairs, "paired_summary": summary})
        };
        let mut comparisons = serde_json::Map::new();
        for (name, reference) in [
            ("against_tokensave", Arm::Tokensave),
            ("against_baseline", Arm::Baseline),
        ] {
            if selected
                .as_ref()
                .is_none_or(|arms| arms.contains(&reference))
            {
                comparisons.insert(name.into(), against(reference));
            }
        }
        result["guided_comparisons"] = comparisons.into();
    }
    if compares_instructions {
        // The version of the instructions is the only difference.
        let (pairs, summary) = compare(
            &records,
            Arm::MonolithicInstructions,
            Arm::SplitInstructions,
        );
        result["instructions_comparison"] =
            json!({"complete_pairs": pairs, "paired_summary": summary});
    }
    if manifest["previous_release"].is_object() {
        // The release and the rules text that it installs are the only difference.
        let (pairs, summary) = compare(&records, Arm::TokensavePrevious, Arm::TokensaveGuided);
        result["release_comparison"] = json!({"complete_pairs": pairs, "paired_summary": summary});
    }
    if manifest["skill"].is_object() {
        // Against `tokensave`, the skill is the only difference.
        let mut comparisons = serde_json::Map::new();
        for (name, reference) in [
            ("against_tokensave", Arm::Tokensave),
            ("against_guided", Arm::TokensaveGuided),
            ("against_baseline", Arm::Baseline),
        ] {
            if records.values().any(|arms| arms.contains_key(&reference)) {
                let (pairs, summary) = compare(&records, reference, Arm::TokensaveSkill);
                comparisons.insert(
                    name.into(),
                    json!({"complete_pairs": pairs, "paired_summary": summary}),
                );
            }
        }
        result["skill_comparisons"] = comparisons.into();
    }
    Ok(result)
}

/// Pairs two arms within each repetition. Deltas are `treatment - reference`.
fn compare(
    records: &BTreeMap<u32, BTreeMap<Arm, Record>>,
    reference: Arm,
    treatment: Arm,
) -> (Vec<Value>, Value) {
    let mut pairs = Vec::new();
    let mut matched_deltas = Vec::new();
    let mut excluded_model_pairs = 0;
    let mut excluded_treatment_pairs = 0;
    let mut excluded_harness_pairs = 0;
    for (rep, arms) in records {
        let (Some(a), Some(b)) = (arms.get(&reference), arms.get(&treatment)) else {
            continue;
        };
        if a.outcome == HARNESS_ERROR || b.outcome == HARNESS_ERROR {
            excluded_harness_pairs += 1;
            continue;
        }
        let treatment_mismatch = a.has_treatment_mismatch() || b.has_treatment_mismatch();
        let delta = if treatment_mismatch {
            excluded_treatment_pairs += 1;
            Value::Null
        } else {
            let delta = trace::delta(a, b);
            if delta["same_reported_model"] == true {
                matched_deltas.push(delta.clone());
            } else {
                excluded_model_pairs += 1;
            }
            delta
        };
        let trajectory = BTreeMap::from([
            (reference, a.metrics.trajectory()),
            (treatment, b.metrics.trajectory()),
        ]);
        pairs.push(json!({
            "repetition": rep, "delta": delta,
            "treatment_mismatch": treatment_mismatch,
            "trajectory": trajectory,
        }));
    }
    let summary = json!({"matched_model_pairs": matched_deltas.len(),
        "excluded_model_pairs": excluded_model_pairs,
        "excluded_treatment_pairs": excluded_treatment_pairs,
        "excluded_harness_pairs": excluded_harness_pairs,
        "metrics": trace::summarize_deltas(&matched_deltas)});
    (pairs, summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn guided_rules_install_times_out() {
        use std::os::unix::fs::PermissionsExt;

        let work = TempDir::new().unwrap();
        let installer = work.path().join("tokensave");
        fs::write(&installer, "#!/bin/sh\nexec sleep 30\n").unwrap();
        fs::set_permissions(&installer, fs::Permissions::from_mode(0o700)).unwrap();

        let error = install_rules(&installer, Duration::from_secs(1))
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "timed out installing TokenSave rules for Claude Code"
        );
    }

    #[test]
    fn program_hash_is_the_sha256_of_the_file() {
        let work = TempDir::new().unwrap();
        let program = work.path().join("tokensave");
        fs::write(&program, "abc").unwrap();
        assert_eq!(
            program_sha256(&program).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(program_sha256(&work.path().join("missing")).is_err());
    }

    /// Allowing a file tool by name would let it leave the checkout.
    #[test]
    fn file_tools_are_not_allowed_outside_the_checkout() {
        for tool in ["Read", "Grep", "Glob", "Edit", "Write"] {
            assert!(!ALLOWED_BUILT_IN_TOOLS.contains(&tool), "{tool}");
        }
    }

    #[test]
    fn preflight_rejects_a_session_with_skills() {
        let session = |skills: Value| {
            let mut trace = Trace::default();
            trace.observe(
                json!({"type": "system", "subtype": "init", "tools": [], "skills": skills}),
                1,
            );
            trace.observe(
                json!({"type": "result", "subtype": "success", "result": "NONE"}),
                2,
            );
            trace.exit_ok = true;
            trace
        };
        assert_eq!(preflight_problem(&session(json!([])), None), None);
        // Older versions of Claude Code do not report the list.
        assert_eq!(preflight_problem(&session(Value::Null), None), None);
        let problem = preflight_problem(&session(json!(["review"])), None).unwrap();
        assert!(problem.contains("loaded skills"), "{problem}");
    }

    /// The evidence for CONTROLS.md. Fields that older records lack are skipped.
    #[test]
    fn published_records_follow_the_controls() {
        let results = Path::new(env!("CARGO_MANIFEST_DIR")).join("benchmarks/agent-pilot/results");
        let mut files = 0;
        for run in fs::read_dir(results).unwrap() {
            for file in fs::read_dir(run.unwrap().path()).into_iter().flatten() {
                let path = file.unwrap().path();
                if path
                    .extension()
                    .is_none_or(|extension| extension != "jsonl")
                {
                    continue;
                }
                files += 1;
                check_controls(&path);
            }
        }
        assert!(files >= 34, "only {files} record files found");
    }

    fn check_controls(path: &Path) {
        let name = path.display();
        let (manifest, preflight, records) = read_records(path).unwrap();
        // A run with one setup check for each arm has a list.
        let preflights = match preflight.unwrap() {
            Value::Array(checks) => checks,
            check => vec![check],
        };
        assert!(!preflights.is_empty(), "{name}");
        for check in preflights {
            assert_eq!(check["preflight_verified"], true, "{name}");
        }
        let version = manifest["claude_version"].as_str().unwrap();
        let expected_version = version.split_whitespace().next();
        let mut native_tools = None;
        for record in records.values().flat_map(BTreeMap::values) {
            let trial = record.trial;
            let context = format!("{name}: {trial:?}");
            let metrics = &record.metrics;
            assert_eq!(
                metrics.model.as_deref(),
                manifest["requested_model"].as_str(),
                "{context}"
            );
            if metrics.claude_version.is_some() {
                assert_eq!(
                    metrics.claude_version.as_deref(),
                    expected_version,
                    "{context}"
                );
            }
            // A trial whose tools were not those of its arm must not pass.
            assert_eq!(
                metrics.treatment_matches(trial.arm),
                Some(record.outcome != TREATMENT_MISMATCH),
                "{context}"
            );
            assert_eq!(record.index_ms.is_some(), trial.arm.indexed(), "{context}");
            assert!(
                manifest["skill"].is_object() || !metrics.has_skills(),
                "{context}"
            );
            if let Some(tools) = metrics.native_tools() {
                assert_eq!(native_tools.get_or_insert(tools), &tools, "{context}");
            }
        }
        // Every arm takes each position in a repetition equally often. An
        // incomplete rotation leaves a difference of one.
        let schedule: Vec<Trial> = serde_json::from_value(manifest["trials"].clone()).unwrap();
        let arms = schedule
            .iter()
            .filter(|trial| trial.repetition == schedule[0].repetition)
            .count();
        let mut positions: BTreeMap<(Arm, usize), usize> = BTreeMap::new();
        for repetition in schedule.chunks(arms) {
            assert_eq!(repetition.len(), arms, "{name}");
            for (position, trial) in repetition.iter().enumerate() {
                assert_eq!(trial.repetition, repetition[0].repetition, "{name}");
                *positions.entry((trial.arm, position)).or_default() += 1;
            }
        }
        for trial in &schedule[..arms] {
            let counts: Vec<usize> = (0..arms)
                .map(|position| positions.get(&(trial.arm, position)).copied().unwrap_or(0))
                .collect();
            let spread = counts.iter().max().unwrap() - counts.iter().min().unwrap();
            assert!(spread <= 1, "{name}: {:?} {counts:?}", trial.arm);
        }
    }

    #[test]
    fn claude_version_must_match_exactly_when_given() {
        let reported = "2.1.354 (Claude Code)";
        assert!(check_claude_version(None, reported).is_ok());
        assert!(check_claude_version(Some("2.1.354"), reported).is_ok());
        assert!(check_claude_version(Some("2.1.35"), reported).is_err());

        let haiku = Model::Haiku45;
        let mut trace = Trace::default();
        assert!(check_session_version(None, haiku, &trace).is_ok());
        assert!(check_session_version(Some("2.1.354"), haiku, &trace).is_err());
        trace.claude_version = Some("2.1.354".into());
        assert!(check_session_version(Some("2.1.354"), haiku, &trace).is_ok());
        trace.claude_version = Some("2.1.355".into());
        assert!(check_session_version(Some("2.1.354"), haiku, &trace).is_err());
    }

    #[test]
    fn preflight_names_the_check_that_failed() {
        let mut trace = Trace::default();
        trace.stderr = "error: unknown option".into();
        assert_eq!(
            preflight_problem(&trace, None).as_deref(),
            Some("error: unknown option")
        );
        trace.exit_ok = true;
        trace.observe(
            json!({"type": "result", "subtype": "success", "result": "# Rules"}),
            1,
        );
        assert!(preflight_problem(&trace, None)
            .unwrap()
            .ends_with("# Rules"));
        trace.answer = "NONE\n".into();
        assert!(preflight_problem(&trace, None)
            .unwrap()
            .contains("TokenSave"));
        trace.observe(json!({"type": "system", "subtype": "init"}), 2);
        assert_eq!(preflight_problem(&trace, None), None);
    }

    #[test]
    fn preflight_record_keeps_retries_and_codes_without_text() {
        let mut trace = Trace::default();
        assert_eq!(
            preflight_record(&trace, None, true, 1),
            json!({"preflight_verified": true, "charged_cents": 1})
        );
        trace.observe(
            json!({"type": "system", "subtype": "api_retry", "attempt": 1,
                "error_status": 429, "error": "rate_limit"}),
            5,
        );
        trace.observe(
            json!({"type": "result", "subtype": "success", "is_error": true,
                "terminal_reason": "api_error", "api_error_status": 429,
                "result": "private limit text", "errors": ["private detail"]}),
            9,
        );
        let record = preflight_record(&trace, None, false, 0);
        assert_eq!(
            record["api_retries"],
            json!([{"event": "api_retry", "t_ms": 5, "attempt": 1,
                "status": 429, "error": "rate_limit"}])
        );
        assert_eq!(record["failure"]["service_error"], true);
        assert!(!record.to_string().contains("private"), "{record}");
    }

    fn test_login() -> Login {
        Login {
            variable: Login::TOKEN,
            value: "test-login".into(),
        }
    }

    #[tokio::test]
    async fn stderr_is_bounded_and_omits_the_login() {
        // The second login value is cut by the limit.
        let filler = "x".repeat(MAX_STDERR_BYTES - "bad test-login ".len() - 5);
        let input = format!("bad test-login {filler}test-login{}", "y".repeat(100_000));
        let text = StderrReader::spawn(io::Cursor::new(input.into_bytes()))
            .finish(&test_login())
            .await;
        assert!(text.starts_with("bad [login] x"));
        assert!(text.ends_with('x'), "{text}");
        assert!(text.len() <= MAX_STDERR_BYTES);
    }

    #[tokio::test]
    async fn stderr_held_open_by_another_process_does_not_block() {
        let (mut writer, reader) = tokio::io::duplex(64);
        tokio::io::AsyncWriteExt::write_all(&mut writer, b"unknown option")
            .await
            .unwrap();
        let started = Instant::now();
        let text = StderrReader::spawn(reader).finish(&test_login()).await;
        assert_eq!(text, "unknown option");
        assert!(started.elapsed() < 10 * STDERR_GRACE);
        drop(writer);
    }

    #[test]
    fn sessions_must_report_the_requested_model() {
        let mut trace = Trace::default();
        // A session that failed before reporting a model is judged by its outcome.
        assert!(!trace.finished());
        assert!(check_session_version(None, Model::Sonnet56, &trace).is_ok());
        // A finished session must report one.
        trace.exit_ok = true;
        trace.success_result = true;
        assert!(trace.finished());
        assert!(check_session_version(None, Model::Sonnet56, &trace).is_err());
        trace.model = Some("claude-haiku-4-5-20251001".into());
        assert!(check_session_version(None, Model::Haiku45, &trace).is_ok());
        assert!(check_session_version(None, Model::Sonnet56, &trace).is_err());
        trace.model = Some("claude-sonnet-5-6".into());
        assert!(check_session_version(None, Model::Sonnet56, &trace).is_ok());
    }

    #[test]
    fn plans_default_to_haiku_and_record_the_model() {
        let options = parse_plan(&[]).unwrap();
        assert_eq!(options.model.id(), "claude-haiku-4-5-20251001");
        assert_eq!(
            serde_json::to_value(&options).unwrap()["model"],
            "haiku-4-5"
        );
        let sonnet = parse_plan(&["--model", "sonnet-5-6"]).unwrap();
        assert_eq!(sonnet.model.id(), "claude-sonnet-5-6");
        assert!(parse_plan(&["--model", "opus"]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn pinned_program_survives_a_relinked_update() {
        let directory = TempDir::new().unwrap();
        let root = directory.path().canonicalize().unwrap();
        for version in ["1", "2"] {
            fs::write(root.join(version), version).unwrap();
        }
        let link = root.join("claude");
        std::os::unix::fs::symlink(root.join("1"), &link).unwrap();
        let program = pinned(&link);
        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(root.join("2"), &link).unwrap();
        assert_eq!(program, root.join("1"));
        assert_eq!(
            pinned(Path::new("no-such-program")),
            Path::new("no-such-program")
        );
    }

    #[test]
    fn plan_keeps_pairs_adjacent_and_reserves_preflight() {
        let mut options = PlanOptions {
            task: TaskId::BuildLockPackageFields,
            guided: false,
            compare_rules: None,
            skill: None,
            previous_tokensave: None,
            arms: None,
            repetitions: 3,
            seed: 948,
            trial_budget_cents: None,
            total_budget_cents: None,
            model: Model::Haiku45,
        };
        let (schedule, reserved) = options.schedule().unwrap();
        assert_eq!(reserved, 105);
        assert_eq!(schedule.len(), 6);
        for pair in schedule.chunks_exact(2) {
            assert_eq!(pair[0].repetition, pair[1].repetition);
            assert_ne!(pair[0].arm, pair[1].arm);
            assert_eq!(pair[0].arm == Arm::Baseline, pair[0].repetition % 2 == 0);
        }
        options.total_budget_cents = Some(104);
        assert!(options.schedule().is_err());

        options.task = TaskId::SourceReaderCallers;
        options.total_budget_cents = None;
        assert_eq!(options.schedule().unwrap().1, 154);
        options.trial_budget_cents = Some(10);
        assert_eq!(options.schedule().unwrap().1, 70);
        options.guided = true;
        options.trial_budget_cents = None;
        let (schedule, reserved) = options.schedule().unwrap();
        assert_eq!(reserved, 220);
        assert_eq!(schedule.len(), 9);
        // Seed 1 used to put the guided arm last twice and never first.
        for seed in [1, 948, 0, 2, u64::MAX] {
            options.seed = seed;
            options.repetitions = 6;
            options.total_budget_cents = Some(1000);
            let (schedule, _) = options.schedule().unwrap();
            for cycle in schedule.chunks_exact(9) {
                for position in 0..3 {
                    let arms: std::collections::BTreeSet<_> = cycle
                        .chunks_exact(3)
                        .map(|trials| trials[position].arm)
                        .collect();
                    assert_eq!(arms.len(), 3, "seed {seed}, position {position}");
                }
            }
        }
        options.total_budget_cents = None;
        options.guided = false;
        options.compare_rules = Some("rules.md".into());
        options.total_budget_cents = Some(1000);
        for seed in [0, 1, u64::MAX] {
            options.seed = seed;
            options.repetitions = 6;
            let (schedule, reserved) = options.schedule().unwrap();
            assert_eq!(reserved, 13 * options.trial_budget());
            let first: Vec<_> = schedule.chunks_exact(2).map(|pair| pair[0].arm).collect();
            for cycle in first.chunks_exact(2) {
                assert!(cycle.contains(&Arm::TokensaveGuided), "seed {seed}");
                assert!(cycle.contains(&Arm::TokensaveCandidate), "seed {seed}");
            }
        }
        options.compare_rules = None;
        options.total_budget_cents = None;
        options.skill = Some("SKILL.md".into());
        options.repetitions = 3;
        let (schedule, _) = options.schedule().unwrap();
        let first: std::collections::BTreeSet<_> = schedule
            .chunks_exact(3)
            .map(|trials| trials[0].arm)
            .collect();
        let arms = [Arm::Baseline, Arm::Tokensave, Arm::TokensaveSkill];
        assert_eq!(first, arms.into());
        options.arms = Some(vec![Arm::Baseline, Arm::Tokensave]);
        assert!(options.schedule().is_err(), "the skill needs its arm");
        options.skill = None;
        options.arms = Some(arms.into());
        assert!(options.schedule().is_err(), "the arm needs a skill");
        options.arms = None;
        options.previous_tokensave = Some("tokensave".into());
        let (schedule, _) = options.schedule().unwrap();
        let first: std::collections::BTreeSet<_> = schedule
            .chunks_exact(3)
            .map(|trials| trials[0].arm)
            .collect();
        let releases = [Arm::Baseline, Arm::TokensaveGuided, Arm::TokensavePrevious];
        assert_eq!(first, releases.into(), "each arm takes each position");
        options.previous_tokensave = None;
        options.trial_budget_cents = Some(10);
        let resolved = options.resolve();
        assert_eq!(resolved.trial_budget_cents, Some(10));
        assert_eq!(resolved.total_budget_cents, Some(154));
    }

    #[test]
    fn reports_completed_pairs_without_using_failed_timings() {
        let work = TempDir::new().unwrap();
        let path = work.path().join("results.jsonl");
        let mut file = File::create(&path).unwrap();
        write_record(&mut file, &json!({"schema": "tokensave-agent-pilot/1"})).unwrap();
        for (repetition, arm, outcome, model) in [
            (0, Arm::Baseline, "pass", "same-model"),
            (0, Arm::Tokensave, "check_failed", "same-model"),
            (1, Arm::Baseline, "pass", "same-model"),
            (1, Arm::Tokensave, "pass", "different-model"),
            (2, Arm::Baseline, "pass", "same-model"),
            (2, Arm::Tokensave, TREATMENT_MISMATCH, "same-model"),
            (3, Arm::Baseline, TREATMENT_MISMATCH, "different-model"),
            (3, Arm::Tokensave, "pass", "same-model"),
        ] {
            let mut metrics = Trace::default();
            metrics.wall_ms = 25;
            metrics.cost_usd = Some(0.01);
            let connected = arm == Arm::Tokensave;
            metrics.observe(
                json!({
                    "type": "system", "subtype": "init", "model": model,
                    "mcp_servers": [{"name": "tokensave", "status":
                        if connected { "connected" } else { "disconnected" }}],
                    "tools": ["ToolSearch"],
                }),
                0,
            );
            write_record(
                &mut file,
                &Record {
                    trial: Trial { arm, repetition },
                    outcome: outcome.into(),
                    index_ms: None,
                    charged_cents: 1,
                    answer_score: None,
                    test_score: None,
                    rule_score: None,
                    metrics,
                },
            )
            .unwrap();
        }
        let summary = report(&path).unwrap();
        assert_eq!(
            summary["arms"]["baseline"]["outcomes"][TREATMENT_MISMATCH],
            1
        );
        assert_eq!(summary["arms"]["tokensave"]["cost_per_success_usd"], 0.02);
        assert_eq!(summary["arms"]["tokensave"]["outcomes"]["check_failed"], 1);
        assert_eq!(
            summary["arms"]["tokensave"]["outcomes"][TREATMENT_MISMATCH],
            1
        );
        assert_eq!(summary["complete_pairs"][0]["delta"]["success"], -1);
        assert!(summary["complete_pairs"][0]["delta"]["wall_ms"].is_null());
        assert_eq!(summary["paired_summary"]["matched_model_pairs"], 1);
        assert_eq!(summary["paired_summary"]["excluded_model_pairs"], 1);
        assert_eq!(summary["paired_summary"]["excluded_treatment_pairs"], 2);
        for repetition in [2, 3] {
            assert_eq!(
                summary["complete_pairs"][repetition]["treatment_mismatch"],
                true
            );
            assert!(summary["complete_pairs"][repetition]["delta"].is_null());
        }
        assert_eq!(
            summary["paired_summary"]["metrics"]["cost_usd"]["samples"],
            1
        );
        assert_eq!(
            summary["paired_summary"]["metrics"]["success"]["mean"],
            -1.0
        );
        assert_eq!(
            summary["paired_summary"]["metrics"]["wall_ms"]["samples"],
            0
        );
        assert!(summary["paired_summary"]["metrics"]["wall_ms"]["mean"].is_null());
    }

    #[test]
    fn excludes_mcp_setup_mismatch_even_when_the_agent_fails() {
        let work = TempDir::new().unwrap();
        let path = work.path().join("results.jsonl");
        let mut file = File::create(&path).unwrap();
        write_record(&mut file, &json!({"schema": "tokensave-agent-pilot/1"})).unwrap();
        for (repetition, tokensave_connected) in [(0, false), (1, true)] {
            for arm in [Arm::Baseline, Arm::Tokensave] {
                let baseline = arm == Arm::Baseline;
                let connected = !baseline && tokensave_connected;
                let mut metrics = Trace::default();
                metrics.timed_out = !baseline;
                metrics.cost_usd = Some(if baseline { 0.02 } else { 0.01 });
                metrics.observe(
                    json!({
                        "type": "system", "subtype": "init", "model": "same-model",
                        "mcp_servers": [{"name": "tokensave", "status":
                            if connected { "connected" } else { "disconnected" }}],
                        "tools": ["ToolSearch"],
                    }),
                    0,
                );
                write_record(
                    &mut file,
                    &Record {
                        trial: Trial { arm, repetition },
                        outcome: if baseline { "pass" } else { "agent_failed" }.into(),
                        index_ms: None,
                        charged_cents: 2,
                        answer_score: None,
                        test_score: None,
                        rule_score: None,
                        metrics,
                    },
                )
                .unwrap();
            }
        }
        let summary = report(&path).unwrap();
        assert_eq!(summary["arms"]["tokensave"]["outcomes"]["agent_failed"], 2);
        assert_eq!(summary["complete_pairs"][0]["treatment_mismatch"], true);
        assert!(summary["complete_pairs"][0]["delta"].is_null());
        assert_eq!(summary["complete_pairs"][1]["treatment_mismatch"], false);
        assert_eq!(summary["complete_pairs"][1]["delta"]["success"], -1);
        assert_eq!(summary["paired_summary"]["excluded_treatment_pairs"], 1);
        assert_eq!(
            summary["paired_summary"]["metrics"]["success"]["samples"],
            1
        );
        assert_eq!(
            summary["paired_summary"]["metrics"]["cost_usd"]["samples"],
            1
        );
    }

    #[test]
    fn guided_arm_is_compared_with_both_references() {
        let work = TempDir::new().unwrap();
        let path = work.path().join("results.jsonl");
        let mut file = File::create(&path).unwrap();
        write_record(
            &mut file,
            &json!({"schema": "tokensave-agent-pilot/1", "candidate_rules": null}),
        )
        .unwrap();
        for (arm, outcome, calls) in [
            (Arm::Baseline, "wrong_answer", 0),
            (Arm::Tokensave, "pass", 0),
            (Arm::TokensaveGuided, "pass", 2),
        ] {
            let mut metrics = Trace::default();
            metrics.cost_usd = Some(0.01);
            metrics.tokensave_calls = calls;
            metrics.observe(
                json!({
                    "type": "system", "subtype": "init", "model": "same-model",
                    "mcp_servers": [{"name": "tokensave", "status":
                        if arm.indexed() { "connected" } else { "disconnected" }}],
                    "tools": ["ToolSearch"],
                }),
                0,
            );
            assert_eq!(metrics.treatment_matches(arm), Some(true));
            write_record(
                &mut file,
                &Record {
                    trial: Trial { arm, repetition: 0 },
                    outcome: outcome.into(),
                    index_ms: None,
                    charged_cents: 1,
                    answer_score: None,
                    test_score: None,
                    rule_score: None,
                    metrics,
                },
            )
            .unwrap();
        }
        let summary = report(&path).unwrap();
        assert_eq!(summary["arms"]["tokensave_guided"]["tokensave_adoption"], 1);
        assert_eq!(summary["complete_pairs"][0]["delta"]["tokensave_calls"], 0);
        let guided = &summary["guided_comparisons"];
        for (reference, name, success) in [
            ("against_tokensave", "tokensave", 0.0),
            ("against_baseline", "baseline", 1.0),
        ] {
            let metrics = &guided[reference]["paired_summary"]["metrics"];
            assert_eq!(metrics["tokensave_calls"]["mean"], 2.0);
            assert_eq!(metrics["success"]["mean"], success);
            let trajectory = &guided[reference]["complete_pairs"][0]["trajectory"];
            assert_eq!(trajectory["tokensave_guided"]["tokensave_calls"], 2);
            assert_eq!(trajectory[name]["tokensave_calls"], 0);
        }
    }

    #[test]
    fn harness_errors_count_against_no_arm() {
        let work = TempDir::new().unwrap();
        let path = work.path().join("results.jsonl");
        let mut file = File::create(&path).unwrap();
        write_record(&mut file, &json!({"schema": "tokensave-agent-pilot/1"})).unwrap();
        for (repetition, arm, outcome) in [
            (0, Arm::Baseline, "pass"),
            (0, Arm::Tokensave, "pass"),
            (1, Arm::Baseline, "pass"),
            (1, Arm::Tokensave, HARNESS_ERROR),
        ] {
            let mut metrics = Trace::default();
            metrics.cost_usd = Some(0.01);
            write_record(
                &mut file,
                &Record {
                    trial: Trial { arm, repetition },
                    outcome: outcome.into(),
                    index_ms: None,
                    charged_cents: 1,
                    answer_score: None,
                    test_score: None,
                    rule_score: None,
                    metrics,
                },
            )
            .unwrap();
        }
        let summary = report(&path).unwrap();
        let arm = &summary["arms"]["tokensave"];
        assert_eq!(arm["trials"], 1);
        assert_eq!(arm["successes"], 1);
        assert_eq!(arm["harness_errors"], 1);
        assert_eq!(arm["cost_per_success_usd"], 0.01);
        assert_eq!(summary["complete_pairs"].as_array().unwrap().len(), 1);
        assert_eq!(summary["paired_summary"]["excluded_harness_pairs"], 1);
    }

    #[test]
    fn candidate_rules_are_compared_only_with_the_installed_rules() {
        let work = TempDir::new().unwrap();
        let path = work.path().join("results.jsonl");
        let mut file = File::create(&path).unwrap();
        write_record(
            &mut file,
            &json!({
                "schema": "tokensave-agent-pilot/1",
                "candidate_rules": {"source": "--compare-rules"},
            }),
        )
        .unwrap();
        for (arm, outcome, calls) in [
            (Arm::TokensaveGuided, "check_failed", 0),
            (Arm::TokensaveCandidate, "pass", 3),
        ] {
            let mut metrics = Trace::default();
            metrics.tokensave_calls = calls;
            metrics.observe(
                json!({
                    "type": "system", "subtype": "init", "model": "same-model",
                    "mcp_servers": [{"name": "tokensave", "status": "connected"}],
                    "tools": ["ToolSearch"],
                }),
                0,
            );
            assert_eq!(metrics.treatment_matches(arm), Some(true));
            let record = Record {
                trial: Trial { arm, repetition: 0 },
                outcome: outcome.into(),
                index_ms: None,
                charged_cents: 1,
                answer_score: None,
                test_score: None,
                rule_score: None,
                metrics,
            };
            write_record(&mut file, &record).unwrap();
        }
        let summary = report(&path).unwrap();
        let arms: Vec<_> = summary["arms"].as_object().unwrap().keys().collect();
        assert_eq!(arms, ["tokensave_guided", "tokensave_candidate"]);
        assert!(summary.get("guided_comparisons").is_none());
        let metrics = &summary["rules_comparison"]["paired_summary"]["metrics"];
        assert_eq!(metrics["tokensave_calls"]["mean"], 3.0);
        assert_eq!(metrics["success"]["mean"], 1.0);
    }

    #[test]
    fn interrupted_rules_run_preserves_comparison_mode() {
        let work = TempDir::new().unwrap();
        let path = work.path().join("results.jsonl");
        let mut file = File::create(&path).unwrap();
        write_record(
            &mut file,
            &json!({
                "schema": "tokensave-agent-pilot/1",
                "candidate_rules": {"source": "--compare-rules"},
            }),
        )
        .unwrap();

        let summary = report(&path).unwrap();
        assert_eq!(summary["arms"], json!({}));
        assert_eq!(summary["rules_comparison"]["complete_pairs"], json!([]));

        write_record(
            &mut file,
            &Record {
                trial: Trial {
                    arm: Arm::TokensaveGuided,
                    repetition: 0,
                },
                outcome: "pass".into(),
                index_ms: None,
                charged_cents: 1,
                answer_score: None,
                test_score: None,
                rule_score: None,
                metrics: Trace::default(),
            },
        )
        .unwrap();

        let summary = report(&path).unwrap();
        let arms: Vec<_> = summary["arms"].as_object().unwrap().keys().collect();
        assert_eq!(arms, ["tokensave_guided"]);
        assert!(summary.get("guided_comparisons").is_none());
        assert_eq!(summary["rules_comparison"]["complete_pairs"], json!([]));
    }

    #[test]
    fn candidate_rules_must_have_text() {
        let work = TempDir::new().unwrap();
        let path = work.path().join("rules.md");
        assert!(read_rules(&path).is_err());
        fs::write(&path, " \n").unwrap();
        assert!(read_rules(&path).is_err());
        fs::write(&path, "Use TokenSave.\n").unwrap();
        assert_eq!(read_rules(&path).unwrap(), "Use TokenSave.\n");
    }

    #[derive(clap::Parser)]
    struct PlanCli {
        #[command(flatten)]
        plan: PlanOptions,
    }

    fn parse_plan(args: &[&str]) -> Result<PlanOptions, clap::Error> {
        use clap::Parser;
        PlanCli::try_parse_from([&["plan"], args].concat()).map(|cli| cli.plan)
    }

    #[test]
    fn selected_arms_alternate_and_reserve_only_their_budget() {
        let plan = parse_plan(&["--arms", "tokensave_guided,baseline", "--repetitions", "2"]);
        let plan = plan.unwrap();
        let (schedule, reserved) = plan.schedule().unwrap();
        assert_eq!(reserved, 5 * plan.trial_budget());
        let first: Vec<_> = schedule.chunks_exact(2).map(|pair| pair[0].arm).collect();
        assert!(first.contains(&Arm::Baseline) && first.contains(&Arm::TokensaveGuided));

        let swapped = parse_plan(&["--arms", "baseline,tokensave_guided", "--repetitions", "2"]);
        let (swapped, _) = swapped.unwrap().schedule().unwrap();
        assert_eq!(json!(schedule), json!(swapped));

        for single in ["baseline", "baseline,baseline"] {
            assert!(parse_plan(&["--arms", single]).unwrap().schedule().is_err());
        }
        // The candidate arm needs a rules file, which only `--compare-rules` takes.
        assert!(parse_plan(&["--arms", "baseline,tokensave_candidate"]).is_err());
        // The same holds for the previous release and `--previous-tokensave`.
        assert!(parse_plan(&["--arms", "baseline,tokensave_previous"]).is_err());
        assert!(parse_plan(&["--previous-tokensave", "old"]).is_ok());
        assert!(parse_plan(&["--previous-tokensave", "old", "--guided"]).is_err());
        assert!(parse_plan(&["--guided", "--arms", "baseline,tokensave"]).is_err());
        assert!(parse_plan(&["--compare-rules", "f", "--arms", "baseline,tokensave"]).is_err());
    }

    #[test]
    fn report_omits_arms_that_were_not_selected() {
        let work = TempDir::new().unwrap();
        let path = work.path().join("results.jsonl");
        let mut file = File::create(&path).unwrap();
        let manifest = json!({"schema": "tokensave-agent-pilot/1",
            "plan": {"arms": ["baseline", "tokensave_guided"]}});
        write_record(&mut file, &manifest).unwrap();
        // An interrupted run keeps its comparison.
        let summary = report(&path).unwrap();
        let empty = json!([]);
        assert_eq!(summary["arms"], json!({}));
        assert_eq!(
            summary["guided_comparisons"]["against_baseline"]["complete_pairs"],
            empty
        );
        for arm in [Arm::Baseline, Arm::TokensaveGuided] {
            let record = Record {
                trial: Trial { arm, repetition: 0 },
                outcome: "pass".into(),
                index_ms: None,
                charged_cents: 1,
                answer_score: None,
                test_score: None,
                rule_score: None,
                metrics: Trace::default(),
            };
            write_record(&mut file, &record).unwrap();
        }
        let summary = report(&path).unwrap();
        let arms: Vec<_> = summary["arms"].as_object().unwrap().keys().collect();
        assert_eq!(arms, ["baseline", "tokensave_guided"]);
        let comparisons = summary["guided_comparisons"].as_object().unwrap();
        assert_eq!(comparisons.keys().collect::<Vec<_>>(), ["against_baseline"]);
        let pairs = &comparisons["against_baseline"]["complete_pairs"];
        assert_eq!(pairs.as_array().unwrap().len(), 1);
    }
}
