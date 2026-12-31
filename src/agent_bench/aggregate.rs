//! The mix of tasks in `AGGREGATE.md`, calculated from the trial records.
//!
//! `mix.json` lists the runs, one for each task. Each task counts once. No trials
//! are pooled, so a task with fewer pairs has the same weight.

#[cfg(test)]
mod tests;

use std::fmt::{self, Write};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::summary::{self, Kind, LoadedRun};
use super::{Arm, PilotResult, Record};
use crate::stats::{self, RatioInterval};

/// Bootstrap draws, as the page states.
const DRAWS: usize = 10_000;
/// Fixed, so that the same records always give the same intervals.
const SEED: u64 = 107;
const SCHEMA: &str = "tokensave-agent-aggregate/1";

#[derive(Debug, Clone, Copy)]
struct Trial {
    cost: f64,
    passed: bool,
    seconds: f64,
}

/// The native and the TokenSave trial of one repetition.
type Pair = [Trial; 2];

/// One pass over the tasks. Index 0 is native tools, index 1 is TokenSave.
struct Totals {
    cost: [f64; 2],
    correct: [f64; 2],
    seconds: [f64; 2],
}

impl Totals {
    fn cost_ratio(&self) -> f64 {
        self.cost[1] / self.cost[0]
    }

    fn correct_difference(&self) -> f64 {
        self.correct[1] - self.correct[0]
    }

    fn cost_per_correct(&self, arm: usize) -> Option<f64> {
        (self.correct[arm] > 0.0).then(|| self.cost[arm] / self.correct[arm])
    }

    fn cost_per_correct_ratio(&self) -> Option<f64> {
        Some(self.cost_per_correct(1)? / self.cost_per_correct(0)?)
    }
}

/// Adds the mean cost, pass rate and time of each task, so that each counts once.
fn totals<T: AsRef<[Pair]>>(tasks: &[T]) -> Totals {
    let mut totals = Totals {
        cost: [0.0; 2],
        correct: [0.0; 2],
        seconds: [0.0; 2],
    };
    for pairs in tasks.iter().map(AsRef::as_ref) {
        let count = pairs.len() as f64;
        for arm in 0..2 {
            let trials = pairs.iter().map(|pair| pair[arm]);
            totals.cost[arm] += trials.clone().map(|t| t.cost).sum::<f64>() / count;
            totals.correct[arm] += trials.clone().filter(|t| t.passed).count() as f64 / count;
            totals.seconds[arm] += trials.map(|t| t.seconds).sum::<f64>() / count;
        }
    }
    totals
}

/// The 2.5% and 97.5% points of the draws.
#[derive(Debug, Clone, Copy, Serialize)]
struct Bounds {
    low: f64,
    high: f64,
}

fn bounds(mut draws: Vec<f64>) -> Option<Bounds> {
    draws.sort_by(f64::total_cmp);
    (!draws.is_empty()).then(|| Bounds {
        low: stats::percentile(&draws, 2.5),
        high: stats::percentile(&draws, 97.5),
    })
}

#[derive(Debug, Serialize)]
struct Mix {
    label: String,
    tasks: usize,
    cost: [f64; 2],
    cost_ratio: f64,
    cost_ratio_bounds: Option<Bounds>,
    correct: [f64; 2],
    correct_difference: f64,
    correct_difference_bounds: Option<Bounds>,
    cost_per_correct: [Option<f64>; 2],
    cost_per_correct_ratio: Option<f64>,
    cost_per_correct_ratio_bounds: Option<Bounds>,
    seconds: [f64; 2],
}

/// Draws the pairs of each task again with replacement and repeats the calculation.
fn mix(label: String, tasks: &[&[Pair]]) -> Mix {
    let mut state = SEED;
    let (mut costs, mut differences, mut per_correct) = (Vec::new(), Vec::new(), Vec::new());
    for _ in 0..DRAWS {
        let drawn: Vec<Vec<Pair>> = tasks
            .iter()
            .map(|pairs| {
                (0..pairs.len())
                    .map(|_| {
                        let index = stats::split_mix_64(&mut state) % pairs.len() as u64;
                        pairs[index as usize]
                    })
                    .collect()
            })
            .collect();
        let draw = totals(&drawn);
        costs.push(draw.cost_ratio());
        differences.push(draw.correct_difference());
        per_correct.extend(draw.cost_per_correct_ratio());
    }
    let observed = totals(tasks);
    Mix {
        label,
        tasks: tasks.len(),
        cost: observed.cost,
        cost_ratio: observed.cost_ratio(),
        cost_ratio_bounds: bounds(costs),
        correct: observed.correct,
        correct_difference: observed.correct_difference(),
        correct_difference_bounds: bounds(differences),
        cost_per_correct: [observed.cost_per_correct(0), observed.cost_per_correct(1)],
        cost_per_correct_ratio: observed.cost_per_correct_ratio(),
        cost_per_correct_ratio_bounds: bounds(per_correct),
        seconds: observed.seconds,
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    /// Record files as `runs.json` names them, one for each task.
    runs: Vec<PathBuf>,
    /// Smaller mixes that show how much depends on single tasks.
    without: Vec<Without>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Without {
    label: String,
    tasks: Vec<String>,
}

#[derive(Debug, Serialize)]
pub(super) struct Report {
    schema: &'static str,
    model: String,
    tasks: Vec<Task>,
    mix: Mix,
    subsets: Vec<Mix>,
    /// Geometric mean cost ratio if the tasks are a sample of possible tasks.
    over_tasks: Option<RatioInterval>,
}

#[derive(Debug, Serialize)]
struct Task {
    task: String,
    file: PathBuf,
    pairs: usize,
    cost_ratio: Option<RatioInterval>,
    passed: [usize; 2],
}

fn trial(record: &Record) -> Option<Trial> {
    Some(Trial {
        cost: record.metrics.cost_usd.filter(|cost| *cost > 0.0)?,
        passed: summary::passed(record),
        seconds: record.metrics.wall_ms as f64 / 1000.0,
    })
}

fn pairs(run: &LoadedRun) -> PilotResult<Vec<Pair>> {
    let usable = summary::pair_up(&run.records, Arm::Baseline, Arm::TokensaveGuided)
        .map(|pairs| pairs.usable)
        .unwrap_or_default();
    if usable.is_empty() {
        return Err(format!(
            "{} has no pair of native tools and TokenSave with rules",
            run.file.display()
        )
        .into());
    }
    usable
        .into_iter()
        .map(|(native, tokensave)| Ok([trial(native), trial(tokensave)]))
        .map(|pair: PilotResult<[Option<Trial>; 2]>| match pair? {
            [Some(native), Some(tokensave)] => Ok([native, tokensave]),
            _ => Err(format!("{} has a trial without a cost", run.file.display()).into()),
        })
        .collect()
}

pub(super) fn analyze(runs: &Path, mix_file: &Path) -> PilotResult<Report> {
    let selection: Selection = serde_json::from_slice(&fs::read(mix_file)?)?;
    let mut loaded = summary::load_runs(runs)?;
    let mut tasks = Vec::new();
    let mut all = Vec::new();
    let mut models = Vec::new();
    for file in &selection.runs {
        let position = loaded
            .iter()
            .position(|run| run.file == *file)
            .ok_or_else(|| format!("{} is not in {}", file.display(), runs.display()))?;
        let run = loaded.swap_remove(position);
        if run.kind != Kind::Main {
            return Err(format!("{} is not a main run", file.display()).into());
        }
        if tasks.iter().any(|task: &Task| task.task == run.task) {
            return Err(format!("the mix has {} twice", run.task).into());
        }
        let pairs = pairs(&run)?;
        let ratios: Vec<f64> = pairs.iter().map(|[a, b]| b.cost / a.cost).collect();
        tasks.push(Task {
            task: run.task,
            file: run.file,
            pairs: pairs.len(),
            cost_ratio: stats::geometric_mean_interval(&ratios),
            passed: [0, 1].map(|arm| pairs.iter().filter(|pair| pair[arm].passed).count()),
        });
        models.push(run.model);
        all.push(pairs);
    }
    models.sort();
    models.dedup();
    let [model] = models.as_slice() else {
        return Err(format!("a mix needs runs of one model, not {models:?}").into());
    };
    let everything: Vec<&[Pair]> = all.iter().map(Vec::as_slice).collect();
    let mut subsets = Vec::new();
    for without in selection.without {
        if let Some(unknown) = without
            .tasks
            .iter()
            .find(|name| tasks.iter().all(|task| task.task != **name))
        {
            return Err(format!("{unknown} is not a task of the mix").into());
        }
        let kept: Vec<&[Pair]> = tasks
            .iter()
            .zip(&everything)
            .filter(|(task, _)| !without.tasks.contains(&task.task))
            .map(|(_, pairs)| *pairs)
            .collect();
        if kept.is_empty() {
            return Err(format!("{:?} leaves no task", without.label).into());
        }
        subsets.push(mix(without.label, &kept));
    }
    let means: Vec<f64> = tasks
        .iter()
        .filter_map(|task| task.cost_ratio.map(|ratio| ratio.mean))
        .collect();
    let over_tasks = (means.len() == tasks.len())
        .then(|| stats::geometric_mean_interval(&means))
        .flatten();
    Ok(Report {
        schema: SCHEMA,
        model: model.clone(),
        mix: mix(format!("All {} tasks", tasks.len()), &everything),
        tasks,
        subsets,
        over_tasks,
    })
}

/// A number with its sign, and the minus sign that the page uses.
fn signed(value: f64) -> String {
    format!("{value:+.1}").replace('-', "\u{2212}")
}

fn ratio(value: Option<f64>, bounds: Option<Bounds>) -> (String, String) {
    let value = summary::number(value, 2);
    let bounds = bounds.map_or_else(
        || "n/a".into(),
        |b| format!("{:.2} to {:.2}", b.low, b.high),
    );
    (value, bounds)
}

fn dollars(value: Option<f64>) -> String {
    format!("${}", summary::number(value, 2))
}

impl Report {
    pub(super) fn markdown(&self) -> Result<String, fmt::Error> {
        let mix = &self.mix;
        let count = mix.tasks;
        let mut out = format!("# Mix of {count} tasks, {}\n\n", self.model);
        out.push_str(
            "| One pass over the tasks | Native tools | TokenSave | Ratio or difference (95% interval) |\n\
             |---|---:|---:|---:|\n",
        );
        let (value, bounds) = ratio(Some(mix.cost_ratio), mix.cost_ratio_bounds);
        writeln!(
            out,
            "| **Cost** | {} | {} | **{value}** ({bounds}) |",
            dollars(Some(mix.cost[0])),
            dollars(Some(mix.cost[1]))
        )?;
        let difference = mix.correct_difference_bounds.map_or_else(
            || "n/a".into(),
            |b| format!("{} to {}", signed(b.low), signed(b.high)),
        );
        writeln!(
            out,
            "| Expected correct answers | {:.1} of {count} | {:.1} of {count} | {} ({difference}) |",
            mix.correct[0],
            mix.correct[1],
            signed(mix.correct_difference)
        )?;
        let (value, bounds) = ratio(
            mix.cost_per_correct_ratio,
            mix.cost_per_correct_ratio_bounds,
        );
        writeln!(
            out,
            "| **Cost per correct answer** | {} | {} | **{value}** ({bounds}) |",
            dollars(mix.cost_per_correct[0]),
            dollars(mix.cost_per_correct[1])
        )?;
        writeln!(
            out,
            "| Agent time, without building the index | {:.0} s | {:.0} s | not tested |",
            mix.seconds[0], mix.seconds[1]
        )?;

        out.push_str(
            "\n| Task | Pairs | Cost ratio (95% interval) | Passed, native | Passed, TokenSave |\n\
             |---|---:|---:|---:|---:|\n",
        );
        for task in &self.tasks {
            let interval = task.cost_ratio.map_or_else(
                || "n/a".into(),
                |r| format!("{:.2} ({:.2} to {:.2})", r.mean, r.low, r.high),
            );
            writeln!(
                out,
                "| [`{}`]({}) | {} | {interval} | {} | {} |",
                task.task,
                task.file.display(),
                task.pairs,
                task.passed[0],
                task.passed[1]
            )?;
        }

        out.push_str(
            "\n| Mix | Cost ratio (95% interval) | Cost per correct answer (95% interval) |\n\
             |---|---:|---:|\n",
        );
        for row in std::iter::once(mix).chain(&self.subsets) {
            let (cost, cost_bounds) = ratio(Some(row.cost_ratio), row.cost_ratio_bounds);
            let (each, each_bounds) = ratio(
                row.cost_per_correct_ratio,
                row.cost_per_correct_ratio_bounds,
            );
            writeln!(
                out,
                "| {} | {cost} ({cost_bounds}) | {each} ({each_bounds}) |",
                row.label
            )?;
        }
        if let Some(r) = self.over_tasks {
            writeln!(
                out,
                "\nIf the tasks are a sample of possible tasks, the geometric mean cost ratio is \
                 {:.2} with an interval of {:.2} to {:.2}.",
                r.mean, r.low, r.high
            )?;
        }
        Ok(out)
    }
}
