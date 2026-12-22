//! One overview of every published run, built from the trial records.
//!
//! `runs.json` lists the record files, because the records do not say whether a
//! run was a calibration or which trials its report left out. Each file is
//! summarized on its own. Runs are never pooled.

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{read_records, Arm, Record, Records, HARNESS_ERROR};
use crate::stats;

const SCHEMA: &str = "tokensave-agent-pilot-summary/1";
/// Fewest pairs for a ratio. The interval is too wide to be useful below this.
const MIN_PAIRS: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    /// Planned in advance to compare the arms.
    Main,
    /// Compares the arms with too few trials for most questions.
    Pilot,
    /// Checks a task and its limits. Never used to compare the arms.
    Calibration,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Exclusion {
    repetition: u32,
    reason: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Run {
    /// Path of the record file, relative to the list.
    file: PathBuf,
    kind: Kind,
    #[serde(default)]
    note: Option<String>,
    #[serde(default)]
    exclude: Vec<Exclusion>,
}

#[derive(Debug, Serialize)]
pub(super) struct Summary {
    schema: &'static str,
    runs: Vec<RunSummary>,
}

#[derive(Debug, Serialize)]
struct RunSummary {
    file: PathBuf,
    kind: Kind,
    task: String,
    model: String,
    planned_repetitions: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    excluded: Vec<Exclusion>,
    arms: BTreeMap<Arm, ArmSummary>,
    comparisons: Vec<Comparison>,
}

/// Outcomes and metrics of one arm. A metric is null when any trial lacks it.
#[derive(Debug, Serialize)]
struct ArmSummary {
    trials: usize,
    passed: usize,
    outcomes: BTreeMap<String, usize>,
    harness_errors: usize,
    /// Trials that called TokenSave at least once.
    tokensave_used: usize,
    estimated_cost_usd: Option<f64>,
    estimated_cost_per_pass_usd: Option<f64>,
    median_input_tokens: Option<f64>,
    median_turns: Option<f64>,
    median_native_retrieval_calls: Option<f64>,
    median_tokensave_calls: Option<f64>,
    /// Passed trials only. Excludes index preparation.
    median_passed_wall_seconds: Option<f64>,
}

/// `treatment` against `reference`, paired by repetition.
#[derive(Debug, Serialize)]
struct Comparison {
    reference: Arm,
    treatment: Arm,
    pairs: usize,
    only_reference_passed: u64,
    only_treatment_passed: u64,
    fisher_p: f64,
    mcnemar_p: f64,
    /// Over all pairs, including failures.
    cost: Option<stats::RatioInterval>,
    /// Over all pairs, including failures.
    input_tokens: Option<stats::RatioInterval>,
    /// Over pairs in which both arms passed.
    wall: Option<stats::RatioInterval>,
    /// Like `wall`, and also counts the index built before each trial.
    wall_with_index: Option<stats::RatioInterval>,
}

/// Summarizes every run in the list. Fails if the `results` directory next to
/// the list holds a record file that the list omits.
pub(super) fn summarize(list: &Path) -> Result<Summary, Box<dyn Error>> {
    let root = list.parent().unwrap_or(Path::new(""));
    let runs: Vec<Run> = serde_json::from_slice(&fs::read(list)?)?;
    for file in record_files(root)? {
        if !runs.iter().any(|run| run.file == file) {
            return Err(format!("{} does not list {}", list.display(), file.display()).into());
        }
    }
    let runs = runs
        .into_iter()
        .map(|run| summarize_run(root, run))
        .collect::<Result<_, _>>()?;
    Ok(Summary {
        schema: SCHEMA,
        runs,
    })
}

fn record_files(root: &Path) -> Result<Vec<PathBuf>, Box<dyn Error>> {
    let mut files = Vec::new();
    for run in fs::read_dir(root.join("results"))? {
        let run = run?.path();
        if !run.is_dir() {
            continue;
        }
        for file in fs::read_dir(run)? {
            let file = file?.path();
            if file
                .extension()
                .is_some_and(|extension| extension == "jsonl")
            {
                files.push(file.strip_prefix(root)?.to_owned());
            }
        }
    }
    files.sort();
    Ok(files)
}

fn summarize_run(root: &Path, run: Run) -> Result<RunSummary, Box<dyn Error>> {
    let context = |error: Box<dyn Error>| format!("{}: {error}", run.file.display());
    let (manifest, _, mut records) = read_records(&root.join(&run.file)).map_err(context)?;
    for exclusion in &run.exclude {
        if records.remove(&exclusion.repetition).is_none() {
            return Err(context("excludes a repetition without records".into()).into());
        }
    }
    let text = |key: &str| {
        manifest[key]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| context(format!("manifest has no {key}").into()))
    };
    let mut arms: BTreeMap<Arm, Vec<&Record>> = BTreeMap::new();
    for record in records.values().flat_map(BTreeMap::values) {
        arms.entry(record.trial.arm).or_default().push(record);
    }
    let comparisons = if run.kind == Kind::Calibration {
        Vec::new()
    } else {
        [
            (Arm::Baseline, Arm::Tokensave),
            (Arm::Baseline, Arm::TokensaveGuided),
            (Arm::TokensaveGuided, Arm::TokensaveCandidate),
        ]
        .into_iter()
        .filter_map(|(reference, treatment)| compare(&records, reference, treatment))
        .collect()
    };
    Ok(RunSummary {
        task: text("task")?,
        model: text("requested_model")?,
        planned_repetitions: manifest["plan"]["repetitions"]
            .as_u64()
            .ok_or_else(|| context("manifest has no repetitions".into()))?,
        arms: arms
            .into_iter()
            .map(|(arm, records)| (arm, summarize_arm(&records)))
            .collect(),
        comparisons,
        file: run.file,
        kind: run.kind,
        note: run.note,
        excluded: run.exclude,
    })
}

fn passed(record: &Record) -> bool {
    record.outcome == "pass"
}

fn summarize_arm(records: &[&Record]) -> ArmSummary {
    let (errors, trials): (Vec<&Record>, Vec<&Record>) = records
        .iter()
        .partition(|record| record.outcome == HARNESS_ERROR);
    let mut outcomes = BTreeMap::new();
    for record in &trials {
        *outcomes.entry(record.outcome.clone()).or_insert(0) += 1;
    }
    let passes = trials.iter().filter(|record| passed(record)).count();
    let cost: Option<f64> = trials.iter().map(|record| record.metrics.cost_usd).sum();
    let median = |metric: fn(&Record) -> Option<u64>| {
        let values: Option<Vec<f64>> = trials
            .iter()
            .map(|record| metric(record).map(|value| value as f64))
            .collect();
        stats::median(&values?)
    };
    let walls: Vec<f64> = trials
        .iter()
        .filter(|record| passed(record))
        .map(|record| record.metrics.wall_ms as f64 / 1000.0)
        .collect();
    ArmSummary {
        trials: trials.len(),
        passed: passes,
        outcomes,
        harness_errors: errors.len(),
        tokensave_used: trials
            .iter()
            .filter(|record| record.metrics.tokensave_calls > 0)
            .count(),
        estimated_cost_usd: cost.filter(|_| !trials.is_empty()),
        estimated_cost_per_pass_usd: cost
            .filter(|_| passes > 0)
            .map(|total| total / passes as f64),
        median_input_tokens: median(|record| record.metrics.total_input_tokens()),
        median_turns: median(|record| record.metrics.reported_turns),
        median_native_retrieval_calls: median(|record| Some(record.metrics.native_calls)),
        median_tokensave_calls: median(|record| Some(record.metrics.tokensave_calls)),
        median_passed_wall_seconds: stats::median(&walls),
    }
}

/// `None` if no repetition has a comparable trial in both arms.
fn compare(records: &Records, reference: Arm, treatment: Arm) -> Option<Comparison> {
    let pairs: Vec<(&Record, &Record)> = records
        .values()
        .filter_map(|arms| arms.get(&reference).zip(arms.get(&treatment)))
        .filter(|(a, b)| {
            [a, b]
                .into_iter()
                .all(|record| record.outcome != HARNESS_ERROR && !record.has_treatment_mismatch())
        })
        .collect();
    if pairs.is_empty() {
        return None;
    }
    let count = |test: fn(bool, bool) -> bool| {
        pairs
            .iter()
            .filter(|(a, b)| test(passed(a), passed(b)))
            .count() as u64
    };
    let total = pairs.len() as u64;
    let (passes_a, passes_b) = (count(|a, _| a), count(|_, b| b));
    let only_reference_passed = count(|a, b| a && !b);
    let only_treatment_passed = count(|a, b| !a && b);
    let tokens = |record: &Record| record.metrics.total_input_tokens().map(|n| n as f64);
    let wall = |record: &Record| Some(record.metrics.wall_ms as f64);
    let with_index =
        |record: &Record| Some((record.metrics.wall_ms + record.index_ms.unwrap_or(0)) as f64);
    let both: Vec<_> = pairs
        .iter()
        .copied()
        .filter(|(a, b)| passed(a) && passed(b))
        .collect();
    Some(Comparison {
        reference,
        treatment,
        pairs: pairs.len(),
        only_reference_passed,
        only_treatment_passed,
        fisher_p: stats::fisher_exact(passes_a, total - passes_a, passes_b, total - passes_b),
        mcnemar_p: stats::mcnemar_exact(only_reference_passed, only_treatment_passed),
        cost: ratio(&pairs, |record| record.metrics.cost_usd),
        input_tokens: ratio(&pairs, tokens),
        wall: ratio(&both, wall),
        wall_with_index: ratio(&both, with_index),
    })
}

/// `None` with too few pairs, or if any trial lacks the metric. Dropping only
/// the incomplete pairs could favor one arm.
fn ratio(
    pairs: &[(&Record, &Record)],
    metric: impl Fn(&Record) -> Option<f64>,
) -> Option<stats::RatioInterval> {
    if pairs.len() < MIN_PAIRS {
        return None;
    }
    let ratios: Vec<f64> = pairs
        .iter()
        .map(|(a, b)| Some(metric(b)? / metric(a)?))
        .collect::<Option<_>>()?;
    stats::geometric_mean_interval(&ratios)
}

fn arm_name(arm: Arm) -> &'static str {
    match arm {
        Arm::Baseline => "Baseline",
        Arm::Tokensave => "TokenSave",
        Arm::TokensaveGuided => "Guided",
        Arm::TokensaveCandidate => "Candidate rules",
    }
}

fn model_name(model: &str) -> &str {
    match model {
        "claude-haiku-4-5-20251001" => "Haiku 4.5",
        "claude-sonnet-5-6" => "Sonnet 5.6",
        other => other,
    }
}

fn number(value: Option<f64>, decimals: usize) -> String {
    value.map_or_else(|| "n/a".into(), |value| format!("{value:.decimals$}"))
}

/// A rounded count with thousands separators.
fn grouped(value: Option<f64>) -> String {
    let Some(value) = value else {
        return "n/a".into();
    };
    let digits = format!("{value:.0}");
    let mut text = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

fn p_value(p: f64) -> String {
    if p < 0.001 {
        "<0.001".into()
    } else if p < 0.01 {
        format!("{p:.3}")
    } else {
        format!("{p:.2}")
    }
}

fn dollars(value: Option<f64>) -> String {
    value.map_or_else(|| "n/a".into(), |value| format!("${value:.3}"))
}

fn interval(ratio: Option<&stats::RatioInterval>) -> String {
    ratio.map_or_else(
        || "n/a".into(),
        |ratio| format!("{:.2} ({:.2} to {:.2})", ratio.mean, ratio.low, ratio.high),
    )
}

/// Reads the cost interval only. The pass counts stand next to it.
fn cost_result(ratio: Option<&stats::RatioInterval>) -> &'static str {
    match ratio {
        Some(ratio) if ratio.high < 1.0 => "lower",
        Some(ratio) if ratio.low > 1.0 => "higher",
        Some(_) => "no difference shown",
        None => "n/a",
    }
}

impl RunSummary {
    fn link(&self) -> String {
        let directory = self.file.parent().unwrap_or(&self.file).display();
        let name = self.file.file_stem().unwrap_or_default().to_string_lossy();
        let run = self
            .file
            .parent()
            .and_then(Path::file_name)
            .unwrap_or_default()
            .to_string_lossy();
        if name == "trials" {
            format!("[{run}]({directory})")
        } else {
            format!("[{run}]({directory}), `{name}`")
        }
    }

    fn write_comparisons(&self, out: &mut String) -> std::fmt::Result {
        for c in &self.comparisons {
            let passes = |arm| self.arms.get(&arm).map_or(0, |summary| summary.passed);
            writeln!(
                out,
                "| `{}` | {} | {} | {} vs {} | {} | {} vs {} | {} | {} | {} | {} | {} | {} | {} |",
                self.task,
                model_name(&self.model),
                self.link(),
                arm_name(c.treatment),
                arm_name(c.reference),
                c.pairs,
                passes(c.treatment),
                passes(c.reference),
                p_value(c.fisher_p),
                p_value(c.mcnemar_p),
                interval(c.cost.as_ref()),
                cost_result(c.cost.as_ref()),
                interval(c.input_tokens.as_ref()),
                interval(c.wall.as_ref()),
                interval(c.wall_with_index.as_ref()),
            )?;
        }
        Ok(())
    }

    fn write_arms(&self, out: &mut String) -> std::fmt::Result {
        for (arm, summary) in &self.arms {
            let outcomes: Vec<String> = summary
                .outcomes
                .iter()
                .map(|(outcome, count)| format!("{count} `{outcome}`"))
                .collect();
            let used = if arm.indexed() {
                format!("{} of {}", summary.tokensave_used, summary.trials)
            } else {
                "n/a".into()
            };
            writeln!(
                out,
                "| `{}` | {} | {} | {} | {} of {} | {} | {} | {} | {} | {} | {} | {} | {} |",
                self.task,
                model_name(&self.model),
                self.link(),
                arm_name(*arm),
                summary.passed,
                summary.trials,
                outcomes.join(", "),
                used,
                dollars(summary.estimated_cost_usd),
                dollars(summary.estimated_cost_per_pass_usd),
                grouped(summary.median_input_tokens),
                number(summary.median_turns, 1),
                number(summary.median_native_retrieval_calls, 1),
                number(summary.median_passed_wall_seconds, 1),
            )?;
        }
        Ok(())
    }
}

const INTRODUCTION: &str = "\
# Agent pilot results

Every published run of the agent pilot, one row per run. This file is generated from the
trial records. Do not edit it. After adding a run, list it in [`runs.json`](runs.json) and
run:

```sh
tokensave-bench agent summary --runs benchmarks/agent-pilot/runs.json > benchmarks/agent-pilot/RESULTS.md
tokensave-bench agent summary --runs benchmarks/agent-pilot/runs.json --format json > benchmarks/agent-pilot/results.json
```

- **Runs are not pooled.** Tasks, prompts, TokenSave builds and isolation differ between runs.
  Each run's own report explains its setup and limits.
- **Isolation:** in the runs of 2026-12-20, Claude Code used the operator's real `HOME`. Later
  runs use an isolated one.
- **Arms:** Baseline has native tools only. TokenSave adds the TokenSave tools. Guided also
  adds the rules text that `tokensave install` writes.
";

const COMPARISON_NOTES: &str = "\
Ratios are the first arm divided by the second: geometric means of the paired ratios, with a
95% t interval on their logarithms. Below 1.00, the first arm used less.

- **Cost and input tokens** cover all pairs, including failures.
- **Agent time** covers only pairs in which both arms passed. The last column also counts the
  index that is built before each trial.
- **Cost result** reads only the interval. Compare it with the passes.
- **Fisher** compares the pass counts, and **McNemar** uses the pairs. Both are exact and
  two-sided. No p-value is corrected for the number of runs.
";

const COMPARISON_HEADER: &str = "
| Task | Model | Run | Arms | Pairs | Passed | Fisher p | McNemar p | Cost ratio | Cost result | Input token ratio | Agent time ratio | With index preparation |
|---|---|---|---|---:|---:|---:|---:|---:|---|---:|---:|---:|
";

const ARM_HEADER: &str = "
| Task | Model | Run | Arm | Passed | Outcomes | Used TokenSave | Estimated cost | Cost per pass | Median input tokens | Median turns | Median native retrieval calls | Median agent seconds, passed |
|---|---|---|---|---:|---|---:|---:|---:|---:|---:|---:|---:|
";

const MISSING: &str = "
## What the records do not hold

- **Billed cost:** Claude Code reports an estimate, not the billed amount. Every cost here is
  that estimate.
- **Prompts, answers, patches and tool arguments:** left out on purpose, so failures can be
  counted but not always explained.
- **Failure reasons before #75:** older `agent_failed` trials do not say whether a limit or an
  API error stopped them.
- **Indexing cost:** index time is recorded, but not its memory or processor use.
";

impl Summary {
    pub(super) fn markdown(&self) -> Result<String, std::fmt::Error> {
        let mut out = String::from(INTRODUCTION);
        for (title, kind) in [("Main runs", Kind::Main), ("Pilots", Kind::Pilot)] {
            let runs = || self.runs.iter().filter(move |run| run.kind == kind);
            write!(out, "\n## {title}\n\n")?;
            if kind == Kind::Main {
                out.push_str(COMPARISON_NOTES);
            } else {
                out.push_str("Too few trials for most questions. The columns are the same.\n");
            }
            out.push_str(COMPARISON_HEADER);
            for run in runs() {
                run.write_comparisons(&mut out)?;
            }
            write!(out, "\n### {title}: outcomes and metrics per arm\n")?;
            out.push_str(ARM_HEADER);
            for run in runs() {
                run.write_arms(&mut out)?;
            }
        }
        out.push_str(
            "\n## Calibrations\n\nThese check a task and its limits. They do not compare the arms.\n",
        );
        out.push_str(ARM_HEADER);
        for run in self.runs.iter().filter(|run| run.kind == Kind::Calibration) {
            run.write_arms(&mut out)?;
        }
        out.push_str("\n## Notes on single runs\n\n");
        for run in &self.runs {
            if let Some(note) = &run.note {
                writeln!(out, "- {}: {note}", run.link())?;
            }
            for exclusion in &run.excluded {
                writeln!(
                    out,
                    "- {}: repetition {} is left out. {}",
                    run.link(),
                    exclusion.repetition,
                    exclusion.reason
                )?;
            }
        }
        out.push_str(MISSING);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn published() -> (PathBuf, Summary) {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("benchmarks/agent-pilot");
        let summary = summarize(&root.join("runs.json")).unwrap();
        (root, summary)
    }

    #[test]
    fn published_overview_matches_the_records() {
        let (root, summary) = published();
        let regenerate = "regenerate it with the commands at its top";
        let markdown = fs::read_to_string(root.join("RESULTS.md")).unwrap();
        assert!(
            markdown == summary.markdown().unwrap(),
            "RESULTS.md is stale: {regenerate}"
        );
        let json: serde_json::Value =
            serde_json::from_slice(&fs::read(root.join("results.json")).unwrap()).unwrap();
        // Compare parsed text, because printing a float can round its last digit.
        let current = serde_json::to_string(&summary).unwrap();
        let current: serde_json::Value = serde_json::from_str(&current).unwrap();
        assert!(json == current, "results.json is stale: {regenerate}");
    }

    /// The figures come from each run's own report, which was written before
    /// this code existed.
    #[test]
    fn reproduces_the_statistics_of_the_published_reports() {
        let (_, summary) = published();
        let cases = [
            (
                "2026-12-20-source-reader-callers-20",
                "0.28 (0.24 to 0.33)",
                0.003,
            ),
            ("2026-12-20-undecided-calls-16", "0.88 (0.69 to 1.13)", 1.0),
            (
                "2026-12-20-helix-home-path-callers-20",
                "0.53 (0.43 to 0.65)",
                0.23,
            ),
            (
                "2026-12-21-helix-home-path-callers-isolated-20",
                "0.58 (0.50 to 0.67)",
                1.0,
            ),
            ("2026-12-22-helix-short-hex-20", "1.01 (0.88 to 1.17)", 0.72),
            (
                "2026-12-22-helix-home-path-callers-sonnet-20",
                "0.67 (0.59 to 0.76)",
                1.0,
            ),
            (
                "2026-12-22-helix-short-hex-sonnet-20",
                "1.10 (1.03 to 1.19)",
                1.0,
            ),
            (
                "2026-12-22-helix-field-impact-20",
                "1.00 (0.85 to 1.18)",
                0.16,
            ),
        ];
        for (directory, cost, fisher) in cases {
            let run = summary
                .runs
                .iter()
                .find(|run| {
                    run.kind == Kind::Main
                        && run.file.starts_with(Path::new("results").join(directory))
                })
                .unwrap();
            let comparison = &run.comparisons[0];
            assert_eq!(interval(comparison.cost.as_ref()), cost, "{directory}");
            assert!(
                (comparison.fisher_p - fisher).abs() < 0.005,
                "{directory}: {}",
                comparison.fisher_p
            );
        }
        let run = |name: &str| {
            let file = Path::new("results").join(name).join("trials.jsonl");
            let run = summary.runs.iter().find(|run| run.file == file).unwrap();
            &run.comparisons[0]
        };
        let sonnet = run("2026-12-22-helix-home-path-callers-sonnet-20");
        assert_eq!(interval(sonnet.wall.as_ref()), "0.75 (0.71 to 0.79)");
        assert_eq!(
            interval(sonnet.wall_with_index.as_ref()),
            "1.10 (1.02 to 1.20)"
        );
        assert_eq!(
            interval(sonnet.input_tokens.as_ref()),
            "0.93 (0.84 to 1.04)"
        );
        let impact = run("2026-12-22-helix-field-impact-20");
        assert!((impact.mcnemar_p - 0.125).abs() < 1e-9);
        // Both arms passed in only two repetitions.
        assert!(impact.wall.is_none());
    }

    #[test]
    fn calibrations_are_not_compared_and_exclusions_are_applied() {
        let (_, summary) = published();
        for run in &summary.runs {
            assert_eq!(
                run.comparisons.is_empty(),
                run.kind == Kind::Calibration,
                "{}",
                run.file.display()
            );
        }
        let stopped = Path::new("results/2026-12-20-bug-tasks/worktree-config-1.jsonl");
        let run = summary.runs.iter().find(|run| run.file == stopped).unwrap();
        assert_eq!(run.arms[&Arm::Baseline].trials, 3);
        assert_eq!(run.arms[&Arm::Baseline].passed, 3);
    }

    #[test]
    fn small_and_large_numbers_stay_readable() {
        assert_eq!(p_value(0.0002), "<0.001");
        assert_eq!(p_value(0.0033), "0.003");
        assert_eq!(p_value(0.125), "0.12");
        assert_eq!(grouped(Some(1_354_360.0)), "1,354,360");
        assert_eq!(grouped(Some(999.0)), "999");
        assert_eq!(grouped(None), "n/a");
    }

    #[test]
    fn unlisted_records_are_an_error() {
        let directory = tempfile::TempDir::new().unwrap();
        let run = directory.path().join("results/run");
        fs::create_dir_all(&run).unwrap();
        fs::write(run.join("trials.jsonl"), "").unwrap();
        let list = directory.path().join("runs.json");
        fs::write(&list, "[]").unwrap();
        let error = summarize(&list).unwrap_err().to_string();
        assert!(
            error.contains("does not list results/run/trials.jsonl"),
            "{error}"
        );
    }
}
