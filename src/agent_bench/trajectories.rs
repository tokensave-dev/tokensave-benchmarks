//! Compares the tool sequences of the published runs.
//!
//! The records hold tool names, their order, errors and whether a native call
//! repeated an earlier one. They hold no tool arguments, prompts or answers, so
//! this shows what an agent did and never why.

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt::Write;
use std::path::{Path, PathBuf};

use serde::Serialize;

use super::summary::{self, Kind, LoadedRun};
use super::trace::{self, TimeSplit, TOKENSAVE_TOOL_PREFIX};
use super::{Arm, Record, HARNESS_ERROR};
use crate::stats;

const SCHEMA: &str = "tokensave-agent-pilot-trajectories/1";
/// How TokenSave's tools start when an agent leaves out the MCP server's prefix.
/// Claude Code has no tool with such a name.
const UNPREFIXED_TOOL: &str = "tokensave_";

#[derive(Debug, Serialize)]
pub(super) struct Report {
    schema: &'static str,
    runs: Vec<RunTrajectories>,
}

#[derive(Debug, Serialize)]
struct RunTrajectories {
    file: PathBuf,
    kind: Kind,
    task: String,
    model: String,
    arms: BTreeMap<Arm, ArmTrajectories>,
    /// Main runs only.
    examples: Vec<Example>,
}

/// Counts over the trials of one arm, without harness errors.
#[derive(Debug, Default, Serialize)]
struct ArmTrajectories {
    trials: usize,
    /// Trials by the first retrieval call.
    first_retrieval: BTreeMap<Retrieval, usize>,
    used_tokensave: Passes,
    never_used_tokensave: Passes,
    median_tokensave_calls: Option<f64>,
    median_native_calls: Option<f64>,
    native_calls: u64,
    /// Native calls identical to an earlier one with no edit in between.
    native_repeats: u64,
    /// Native calls after the first TokenSave result.
    native_after_tokensave: usize,
    native_errors: usize,
    tokensave_errors: usize,
    /// Calls to a TokenSave tool by a name without the MCP prefix. All fail.
    unprefixed_calls: usize,
    /// `None` if a trial has no usable event times.
    median_seconds: Option<MedianSeconds>,
}

/// Medians over the trials, each part on its own, so they need not add up.
#[derive(Debug, Serialize)]
struct MedianSeconds {
    wall: f64,
    startup: f64,
    model: f64,
    tools: f64,
    /// Part of `tools`.
    tokensave: f64,
    /// After the final result.
    tail: f64,
    /// Median of each trial's own share of the wall time.
    tokensave_percent_of_wall: f64,
    /// The largest share of one trial, which is not a median.
    max_tokensave_percent_of_wall: f64,
}

impl MedianSeconds {
    fn new(trials: &[&Record]) -> Option<Self> {
        let splits: Vec<(f64, TimeSplit)> = trials
            .iter()
            .map(|record| {
                let wall = record.metrics.wall_ms as f64;
                Some((wall, record.metrics.time_split().filter(|_| wall > 0.0)?))
            })
            .collect::<Option<_>>()?;
        let median = |value: fn(f64, &TimeSplit) -> f64| {
            let values: Vec<f64> = splits
                .iter()
                .map(|(wall, split)| value(*wall, split))
                .collect();
            stats::median(&values)
        };
        let percent = |wall: f64, split: &TimeSplit| 100.0 * split.tokensave as f64 / wall;
        Some(Self {
            wall: median(|wall, _| wall / 1000.0)?,
            startup: median(|_, split| split.startup as f64 / 1000.0)?,
            model: median(|_, split| split.model as f64 / 1000.0)?,
            tools: median(|_, split| split.tools as f64 / 1000.0)?,
            tokensave: median(|_, split| split.tokensave as f64 / 1000.0)?,
            tail: median(|_, split| split.tail as f64 / 1000.0)?,
            tokensave_percent_of_wall: median(percent)?,
            max_tokensave_percent_of_wall: splits
                .iter()
                .map(|(wall, split)| percent(*wall, split))
                .reduce(f64::max)?,
        })
    }
}

#[derive(Debug, Default, Serialize)]
struct Passes {
    trials: usize,
    passed: usize,
}

impl Passes {
    fn add(&mut self, passed: bool) {
        self.trials += 1;
        self.passed += usize::from(passed);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
enum Retrieval {
    Tokensave,
    /// A TokenSave tool without the MCP prefix, which does not exist.
    Unprefixed,
    Native,
}

impl Retrieval {
    /// `None` for tools that do not retrieve code, such as `ToolSearch`.
    fn from_tool(tool: &str) -> Option<Self> {
        if tool.starts_with(TOKENSAVE_TOOL_PREFIX) {
            Some(Self::Tokensave)
        } else if tool.starts_with(UNPREFIXED_TOOL) {
            Some(Self::Unprefixed)
        } else {
            trace::is_native_retrieval(tool).then_some(Self::Native)
        }
    }
}

/// One pair of trials, chosen by a fixed rule.
#[derive(Debug, Serialize)]
struct Example {
    selected_as: Vec<Selection>,
    repetition: u32,
    reference: Side,
    treatment: Side,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Selection {
    /// The pair with the median cost ratio.
    MedianCost,
    /// The first pair in which only the reference arm passed.
    OnlyReferencePassed,
    /// The first pair in which only the treatment arm passed.
    OnlyTreatmentPassed,
}

#[derive(Debug, Serialize)]
struct Side {
    arm: Arm,
    outcome: String,
    estimated_cost_usd: Option<f64>,
    input_tokens: Option<u64>,
    steps: Vec<Step>,
}

/// Consecutive calls to one tool.
#[derive(Debug, PartialEq, Eq, Serialize)]
struct Step {
    tool: String,
    calls: usize,
    errors: usize,
    repeats: usize,
}

/// Compares the trajectories of every run in the list that compares arms.
pub(super) fn compare(list: &Path) -> Result<Report, Box<dyn Error>> {
    let runs = summary::load_runs(list)?
        .into_iter()
        .filter(|run| run.kind != Kind::Calibration)
        .map(compare_run)
        .collect();
    Ok(Report {
        schema: SCHEMA,
        runs,
    })
}

fn compare_run(run: LoadedRun) -> RunTrajectories {
    let arms = run
        .arms()
        .into_iter()
        .map(|(arm, records)| (arm, summarize_arm(&records)))
        .collect();
    let examples = if run.kind == Kind::Main {
        run.compared_pairs()
            .iter()
            .flat_map(|pairs| examples(&pairs.usable))
            .collect()
    } else {
        Vec::new()
    };
    RunTrajectories {
        arms,
        examples,
        file: run.file,
        kind: run.kind,
        task: run.task,
        model: run.model,
    }
}

fn summarize_arm(records: &[&Record]) -> ArmTrajectories {
    let trials: Vec<&Record> = records
        .iter()
        .copied()
        .filter(|record| record.outcome != HARNESS_ERROR)
        .collect();
    let median = |count: fn(&Record) -> u64| {
        let counts: Vec<f64> = trials.iter().map(|record| count(record) as f64).collect();
        stats::median(&counts)
    };
    let mut arm = ArmTrajectories {
        trials: trials.len(),
        median_tokensave_calls: median(|record| record.metrics.tokensave_calls),
        median_native_calls: median(|record| record.metrics.native_calls),
        median_seconds: MedianSeconds::new(&trials),
        ..Default::default()
    };
    for record in &trials {
        let passes = if record.metrics.tokensave_calls > 0 {
            &mut arm.used_tokensave
        } else {
            &mut arm.never_used_tokensave
        };
        passes.add(summary::passed(record));
        arm.native_calls += record.metrics.native_calls;
        arm.native_repeats += record.metrics.native_repeats;
        let mut first = None;
        for call in calls(record) {
            let retrieval = Retrieval::from_tool(call.tool);
            first = first.or(retrieval);
            arm.native_after_tokensave += usize::from(call.native_after_tokensave);
            match retrieval {
                Some(Retrieval::Native) => arm.native_errors += usize::from(call.error),
                Some(Retrieval::Tokensave) => arm.tokensave_errors += usize::from(call.error),
                Some(Retrieval::Unprefixed) => arm.unprefixed_calls += 1,
                None => {}
            }
        }
        if let Some(first) = first {
            *arm.first_retrieval.entry(first).or_default() += 1;
        }
    }
    arm
}

struct Call<'a> {
    tool: &'a str,
    error: bool,
    repeated: bool,
    native_after_tokensave: bool,
}

/// The trial's tool calls in order, each with whether its result was an error.
fn calls(record: &Record) -> Vec<Call<'_>> {
    let events = &record.metrics.events;
    let failed: Vec<u64> = events
        .iter()
        .filter(|event| event["event"] == "tool_result" && event["error"] == true)
        .filter_map(|event| event["call"].as_u64())
        .collect();
    events
        .iter()
        .filter(|event| event["event"] == "tool_call")
        .map(|event| Call {
            tool: event["tool"].as_str().unwrap_or_default(),
            error: event["call"]
                .as_u64()
                .is_some_and(|call| failed.contains(&call)),
            repeated: event["repeated"] == true,
            native_after_tokensave: event["native_after_tokensave"] == true,
        })
        .collect()
}

fn steps(record: &Record) -> Vec<Step> {
    let mut steps: Vec<Step> = Vec::new();
    for call in calls(record) {
        if steps.last().is_none_or(|step| step.tool != call.tool) {
            steps.push(Step {
                tool: call.tool.to_owned(),
                calls: 0,
                errors: 0,
                repeats: 0,
            });
        }
        if let Some(step) = steps.last_mut() {
            step.calls += 1;
            step.errors += usize::from(call.error);
            step.repeats += usize::from(call.repeated);
        }
    }
    steps
}

fn examples(pairs: &[(&Record, &Record)]) -> Vec<Example> {
    let first = |reference: bool, treatment: bool| {
        pairs
            .iter()
            .find(|(a, b)| summary::passed(a) == reference && summary::passed(b) == treatment)
            .copied()
    };
    let mut examples: Vec<Example> = Vec::new();
    for (selection, pair) in [
        (Selection::MedianCost, median_cost_pair(pairs)),
        (Selection::OnlyReferencePassed, first(true, false)),
        (Selection::OnlyTreatmentPassed, first(false, true)),
    ] {
        let Some((reference, treatment)) = pair else {
            continue;
        };
        let repetition = reference.trial.repetition;
        if let Some(example) = examples
            .iter_mut()
            .find(|example| example.repetition == repetition)
        {
            example.selected_as.push(selection);
        } else {
            examples.push(Example {
                selected_as: vec![selection],
                repetition,
                reference: side(reference),
                treatment: side(treatment),
            });
        }
    }
    examples
}

/// The lower of the two middle pairs if their number is even. `None` if any
/// trial lacks a cost, because the median would then depend on which ones do.
fn median_cost_pair<'a>(pairs: &[(&'a Record, &'a Record)]) -> Option<(&'a Record, &'a Record)> {
    let mut ratios: Vec<(f64, (&Record, &Record))> = pairs
        .iter()
        .map(|&(a, b)| Some((b.metrics.cost_usd? / a.metrics.cost_usd?, (a, b))))
        .collect::<Option<_>>()?;
    ratios.sort_by(|(a, _), (b, _)| a.total_cmp(b));
    let middle = ratios.len().checked_sub(1)? / 2;
    ratios.get(middle).map(|(_, pair)| *pair)
}

fn side(record: &Record) -> Side {
    Side {
        arm: record.trial.arm,
        outcome: record.outcome.clone(),
        estimated_cost_usd: record.metrics.cost_usd,
        input_tokens: record.metrics.total_input_tokens(),
        steps: steps(record),
    }
}

impl Selection {
    fn describe(self, reference: Arm, treatment: Arm) -> String {
        match self {
            Self::MedianCost => "median cost ratio".into(),
            Self::OnlyReferencePassed => {
                format!(
                    "first in which only {} passed",
                    summary::arm_name(reference)
                )
            }
            Self::OnlyTreatmentPassed => {
                format!(
                    "first in which only {} passed",
                    summary::arm_name(treatment)
                )
            }
        }
    }
}

impl Step {
    fn describe(&self) -> String {
        let mut text = match self.tool.strip_prefix(TOKENSAVE_TOOL_PREFIX) {
            Some(tool) => format!("**{}**", tool.trim_start_matches(UNPREFIXED_TOOL)),
            None => self.tool.clone(),
        };
        if self.calls > 1 {
            text.push_str(&format!(" ×{}", self.calls));
        }
        let mut notes = Vec::new();
        if self.errors > 0 {
            notes.push(format!("{} failed", self.errors));
        }
        if self.repeats > 0 {
            notes.push(format!("{} repeated", self.repeats));
        }
        if !notes.is_empty() {
            text.push_str(&format!(" ({})", notes.join(", ")));
        }
        text
    }
}

impl RunTrajectories {
    fn write_choices(&self, out: &mut String) -> std::fmt::Result {
        for (arm, t) in self.arms.iter().filter(|(arm, _)| arm.indexed()) {
            let first = |choice| t.first_retrieval.get(&choice).copied().unwrap_or(0);
            writeln!(
                out,
                "| `{}` | {} | {} | {} | {} | {} | {} | {} | {} of {} | {} of {} |",
                self.task,
                summary::model_name(&self.model),
                summary::link(&self.file),
                summary::arm_name(*arm),
                t.trials,
                first(Retrieval::Tokensave),
                first(Retrieval::Native),
                first(Retrieval::Unprefixed),
                t.used_tokensave.passed,
                t.used_tokensave.trials,
                t.never_used_tokensave.passed,
                t.never_used_tokensave.trials,
            )?;
        }
        Ok(())
    }

    fn write_calls(&self, out: &mut String) -> std::fmt::Result {
        for (arm, t) in &self.arms {
            let tokensave = |text: String| if arm.indexed() { text } else { "n/a".into() };
            writeln!(
                out,
                "| `{}` | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
                self.task,
                summary::model_name(&self.model),
                summary::link(&self.file),
                summary::arm_name(*arm),
                tokensave(summary::number(t.median_tokensave_calls, 1)),
                summary::number(t.median_native_calls, 1),
                t.native_calls,
                t.native_repeats,
                tokensave(t.native_after_tokensave.to_string()),
                t.native_errors,
                tokensave(t.tokensave_errors.to_string()),
            )?;
        }
        Ok(())
    }

    fn write_times(&self, out: &mut String) -> std::fmt::Result {
        for (arm, t) in &self.arms {
            let time = |value: fn(&MedianSeconds) -> f64, decimals| {
                summary::number(t.median_seconds.as_ref().map(value), decimals)
            };
            let tokensave = |text: String| if arm.indexed() { text } else { "n/a".into() };
            writeln!(
                out,
                "| `{}` | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
                self.task,
                summary::model_name(&self.model),
                summary::link(&self.file),
                summary::arm_name(*arm),
                time(|t| t.wall, 1),
                time(|t| t.startup, 1),
                time(|t| t.model, 1),
                time(|t| t.tools, 2),
                tokensave(time(|t| t.tokensave, 2)),
                tokensave(time(|t| t.tokensave_percent_of_wall, 1)),
                tokensave(time(|t| t.max_tokensave_percent_of_wall, 1)),
            )?;
        }
        Ok(())
    }

    fn write_examples(&self, out: &mut String) -> std::fmt::Result {
        write!(
            out,
            "\n### `{}`, {}\n\n{}\n",
            self.task,
            summary::model_name(&self.model),
            summary::link(&self.file)
        )?;
        for example in &self.examples {
            let (reference, treatment) = (&example.reference, &example.treatment);
            let selected: Vec<String> = example
                .selected_as
                .iter()
                .map(|selection| selection.describe(reference.arm, treatment.arm))
                .collect();
            write!(
                out,
                "\nRepetition {}: {}.\n\n",
                example.repetition,
                selected.join(", and ")
            )?;
            for side in [reference, treatment] {
                let steps: Vec<String> = side.steps.iter().map(Step::describe).collect();
                writeln!(
                    out,
                    "- {}, `{}`, {}, {} input tokens: {}",
                    summary::arm_name(side.arm),
                    side.outcome,
                    summary::dollars(side.estimated_cost_usd),
                    summary::grouped(side.input_tokens.map(|tokens| tokens as f64)),
                    steps.join(" → ")
                )?;
            }
        }
        Ok(())
    }
}

const INTRODUCTION: &str = "\
# Agent pilot trajectories

How agents used their tools in the runs that compare the arms. This page is generated from the
trial records. Do not edit it. [`TRAJECTORY-FINDINGS.md`](TRAJECTORY-FINDINGS.md) explains what it
shows, and [`RESULTS.md`](RESULTS.md) holds outcomes, cost and time. After adding a run, list its
files in [`runs.json`](runs.json) and run:

```sh
tokensave-bench agent trajectories --runs benchmarks/agent-pilot/runs.json > benchmarks/agent-pilot/TRAJECTORIES.md
tokensave-bench agent trajectories --runs benchmarks/agent-pilot/runs.json --format json > benchmarks/agent-pilot/trajectories.json
```

The records hold no tool arguments, prompts or answers. They show what an agent did, not why.
Runs are not pooled, and trials with a harness error are left out.

## Tool choices

Only the arms with TokenSave. The columns under *First search* count trials by their first
retrieval call: a TokenSave tool, a native one (`Read`, `Grep` or `Glob`), or a TokenSave tool
called without its `mcp__tokensave__` prefix, which always fails. `ToolSearch` only loads tool
definitions and is not counted. The agent chose whether to use TokenSave, so the last two
columns do not show its effect.

| Task | Model | Run | Arm | Trials | First search: TokenSave | First search: native | First search: no prefix | Passed, used TokenSave | Passed, never used it |
|---|---|---|---|---:|---:|---:|---:|---:|---:|
";

const CALLS: &str = "
## Redundant searches and errors

- **Repeated** calls are native calls identical to an earlier one, with no edit in between.
  Overlapping searches with different arguments cannot be detected.
- **After TokenSave** counts native calls made after the first TokenSave result. Some are
  needed, for example to read a file before editing it.
- **Failed** calls returned an error to the agent. The reason is not recorded.

Medians are per trial. The other columns are totals for the arm.

| Task | Model | Run | Arm | Median TokenSave calls | Median native calls | Native calls | Repeated | After TokenSave | Failed native | Failed TokenSave |
|---|---|---|---|---:|---:|---:|---:|---:|---:|---:|
";

const TIMES: &str = "
## Where the time goes

Median seconds per trial, by the times at which the runner read each event:

- **Model** is the time without a pending tool call. It includes the network.
- **Tools** is the time with at least one pending call, so parallel calls count once. It includes
  commands such as builds and tests that the agent ran.
- **TokenSave** is the part of *Tools* in which a TokenSave call was pending. The last two
  columns are its share of the whole trial: the median, and the highest of any trial. Faster
  answers alone can save at most that share. Fewer calls can save more.

Each column has its own median, so the parts need not add up to the total. The total also includes the
time from the final result to the exit, but not the time to build the index before a trial.

| Task | Model | Run | Arm | Total | Startup | Model | Tools | TokenSave | TokenSave, % of total | Highest % |
|---|---|---|---|---:|---:|---:|---:|---:|---:|---:|
";

const EXAMPLES: &str = "
## Representative pairs

Fixed rules select up to three pairs from each main run:

1. the pair with the median cost ratio, or the lower of the two middle ones
2. the first repetition in which only the reference arm passed
3. the first repetition in which only the other arm passed

A run without such a pair has fewer. The last two show failures, so they are not typical
trials. Each line lists the calls in order. TokenSave tools are in bold without their prefix,
and `×` counts consecutive calls to the same tool.
";

impl Report {
    pub(super) fn markdown(&self) -> Result<String, std::fmt::Error> {
        let mut out = String::from(INTRODUCTION);
        // Main runs first, then pilots.
        let ordered = || {
            [Kind::Main, Kind::Pilot]
                .into_iter()
                .flat_map(|kind| self.runs.iter().filter(move |run| run.kind == kind))
        };
        for run in ordered() {
            run.write_choices(&mut out)?;
        }
        out.push_str(CALLS);
        for run in ordered() {
            run.write_calls(&mut out)?;
        }
        out.push_str(TIMES);
        for run in ordered() {
            run.write_times(&mut out)?;
        }
        out.push_str(EXAMPLES);
        for run in ordered().filter(|run| !run.examples.is_empty()) {
            run.write_examples(&mut out)?;
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::{json, Value};

    use super::*;

    fn record(repetition: u32, arm: Arm, outcome: &str, cost: f64, tools: &[&str]) -> Record {
        let mut metrics = json!(trace::Trace::default());
        metrics["cost_usd"] = json!(cost);
        metrics["model"] = json!("m");
        let mut events = Vec::new();
        for (call, tool) in tools.iter().enumerate() {
            events.push(json!({"event": "tool_call", "call": call, "tool": tool}));
            events.push(json!({"event": "tool_result", "call": call,
                "error": tool.starts_with(UNPREFIXED_TOOL)}));
        }
        metrics["events"] = json!(events);
        serde_json::from_value(json!({"trial": {"repetition": repetition, "arm": arm},
            "outcome": outcome, "charged_cents": 0, "metrics": metrics}))
        .unwrap()
    }

    #[test]
    fn published_report_matches_the_records() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("benchmarks/agent-pilot");
        let report = compare(&root.join("runs.json")).unwrap();
        let regenerate = "run `agent trajectories` as described in TRAJECTORIES.md";
        let markdown = fs::read_to_string(root.join("TRAJECTORIES.md")).unwrap();
        assert!(
            markdown.replace("\r\n", "\n") == report.markdown().unwrap(),
            "TRAJECTORIES.md is stale: {regenerate}"
        );
        let json: Value =
            serde_json::from_slice(&fs::read(root.join("trajectories.json")).unwrap()).unwrap();
        // Every float is copied from a record or a median, so none can differ.
        let current: Value =
            serde_json::from_str(&serde_json::to_string(&report).unwrap()).unwrap();
        assert!(json == current, "trajectories.json is stale: {regenerate}");
    }

    #[test]
    fn consecutive_calls_form_one_step() {
        let mut trial = record(
            0,
            Arm::TokensaveGuided,
            "pass",
            0.1,
            &[
                "tokensave_context",
                "mcp__tokensave__tokensave_context",
                "Grep",
                "Grep",
                "Read",
            ],
        );
        trial.metrics.events[6]["repeated"] = json!(true);
        let described: Vec<String> = steps(&trial).iter().map(Step::describe).collect();
        assert_eq!(
            described,
            [
                "tokensave_context (1 failed)",
                "**context**",
                "Grep ×2 (1 repeated)",
                "Read"
            ]
        );
    }

    #[test]
    fn the_first_retrieval_ignores_tool_search() {
        let arm = Arm::TokensaveGuided;
        let trials = [
            record(0, arm, "pass", 0.1, &["ToolSearch", "Glob"]),
            record(1, arm, "pass", 0.1, &["tokensave_search", "Glob"]),
            record(2, arm, "pass", 0.1, &["mcp__tokensave__tokensave_search"]),
            record(3, arm, "pass", 0.1, &["ToolSearch"]),
            record(4, arm, HARNESS_ERROR, 0.1, &["Glob"]),
        ];
        let summary = summarize_arm(&trials.iter().collect::<Vec<_>>());
        assert_eq!(summary.trials, 4);
        assert_eq!(summary.unprefixed_calls, 1);
        assert_eq!(
            summary.first_retrieval,
            BTreeMap::from([
                (Retrieval::Tokensave, 1),
                (Retrieval::Unprefixed, 1),
                (Retrieval::Native, 1),
            ])
        );
    }

    #[test]
    fn examples_follow_the_selection_rules() {
        let trial = |repetition, arm, outcome, cost| record(repetition, arm, outcome, cost, &[]);
        let (a, b) = (Arm::Baseline, Arm::TokensaveGuided);
        let trials = [
            (trial(0, a, "pass", 1.0), trial(0, b, "pass", 3.0)),
            (trial(1, a, "pass", 1.0), trial(1, b, "wrong_answer", 2.0)),
            (trial(2, a, "pass", 1.0), trial(2, b, "wrong_answer", 1.0)),
            (trial(3, a, "wrong_answer", 1.0), trial(3, b, "pass", 4.0)),
        ];
        let usable: Vec<_> = trials.iter().map(|(a, b)| (a, b)).collect();
        let selected: Vec<_> = examples(&usable)
            .into_iter()
            .map(|example| (example.repetition, example.selected_as))
            .collect();
        // The cost ratios are 3, 2, 1 and 4, so the lower middle one is 2.
        assert_eq!(
            selected,
            [
                (
                    1,
                    vec![Selection::MedianCost, Selection::OnlyReferencePassed]
                ),
                (3, vec![Selection::OnlyTreatmentPassed]),
            ]
        );
        assert!(examples(&[]).is_empty());
    }
}
