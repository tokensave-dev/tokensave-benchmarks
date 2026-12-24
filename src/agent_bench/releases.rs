//! Compares a candidate TokenSave release with the previous one, from published
//! trial records. Starts no agent. The cost thresholds come from the variation
//! between trials of the same task in earlier runs.

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt::Write;
use std::path::{Path, PathBuf};

use serde::Serialize;

use super::summary::{self, Kind, LoadedRun};
use super::{Arm, Record, HARNESS_ERROR};
use crate::stats;

const SCHEMA: &str = "tokensave-agent-releases/1";
/// Repetitions of the planned release runs. The page lists thresholds for it.
const PLANNED_PAIRS: usize = 20;
/// Two-sided level below which a drop in passes counts as a regression.
const PASS_LEVEL: f64 = 0.05;

/// Spread of the logarithm of the cost between trials of one task and model.
#[derive(Debug, Clone, Copy, Default)]
struct Variation {
    squares: f64,
    degrees: usize,
    trials: usize,
}

impl Variation {
    fn add(&mut self, logs: &[f64]) {
        if logs.len() < 2 {
            return;
        }
        let mean = logs.iter().sum::<f64>() / logs.len() as f64;
        self.squares += logs.iter().map(|log| (log - mean).powi(2)).sum::<f64>();
        self.degrees += logs.len() - 1;
        self.trials += logs.len();
    }

    fn deviation(&self) -> Option<f64> {
        (self.degrees > 0).then(|| (self.squares / self.degrees as f64).sqrt())
    }
}

type Variations = BTreeMap<(String, String), Variation>;

#[derive(Debug, Serialize)]
pub(super) struct Releases {
    schema: &'static str,
    thresholds: Vec<Threshold>,
    comparisons: Vec<Release>,
}

/// The smallest cost increase that a run of `pairs` repetitions finds in four
/// of five cases.
#[derive(Debug, Serialize)]
struct Threshold {
    task: String,
    model: String,
    trials: usize,
    log_cost_deviation: f64,
    pairs: usize,
    cost_ratio: f64,
}

#[derive(Debug, Serialize)]
struct Release {
    file: PathBuf,
    task: String,
    model: String,
    previous: String,
    candidate: String,
    pairs: usize,
    left_out: usize,
    previous_passed: usize,
    candidate_passed: usize,
    mcnemar_p: Option<f64>,
    pass_result: PassResult,
    cost: Option<stats::RatioInterval>,
    cost_threshold: Option<f64>,
    cost_result: CostResult,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum PassResult {
    Regression,
    NoRegressionShown,
    NoData,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum CostResult {
    /// Higher with 95% confidence, and at least by the threshold.
    Regression,
    /// Higher with 95% confidence, but by less than the threshold.
    HigherBelowThreshold,
    Lower,
    /// The interval includes 1.00 and stays below the threshold.
    NoRegressionShown,
    /// The interval includes 1.00 and reaches the threshold.
    Inconclusive,
    NoThreshold,
    NoData,
}

impl PassResult {
    fn new(previous: usize, candidate: usize, mcnemar_p: Option<f64>) -> Self {
        match mcnemar_p {
            None => Self::NoData,
            Some(p) if p < PASS_LEVEL && candidate < previous => Self::Regression,
            Some(_) => Self::NoRegressionShown,
        }
    }

    fn text(self) -> &'static str {
        match self {
            Self::Regression => "**regression**",
            Self::NoRegressionShown => "no regression shown",
            Self::NoData => "n/a",
        }
    }
}

impl CostResult {
    fn new(cost: Option<&stats::RatioInterval>, threshold: Option<f64>) -> Self {
        let Some(cost) = cost else {
            return Self::NoData;
        };
        if cost.high < 1.0 {
            return Self::Lower;
        }
        let Some(threshold) = threshold else {
            return Self::NoThreshold;
        };
        match (cost.low > 1.0, cost.mean >= threshold) {
            (true, true) => Self::Regression,
            (true, false) => Self::HigherBelowThreshold,
            (false, _) if cost.high < threshold => Self::NoRegressionShown,
            (false, _) => Self::Inconclusive,
        }
    }

    fn text(self) -> &'static str {
        match self {
            Self::Regression => "**regression**",
            Self::HigherBelowThreshold => "higher, below the threshold",
            Self::Lower => "lower",
            Self::NoRegressionShown => "no regression shown",
            Self::Inconclusive => "inconclusive",
            Self::NoThreshold => "no threshold for this task and model",
            Self::NoData => "n/a",
        }
    }
}

/// `None` if the records do not allow a threshold.
fn cost_threshold(variation: Option<&Variation>, pairs: usize) -> Option<f64> {
    let deviation = variation?.deviation()?;
    // Both releases vary between trials, so the variances add.
    stats::detectable_ratio(deviation * std::f64::consts::SQRT_2, pairs)
}

/// Compares every release run in the list.
pub(super) fn compare(list: &Path) -> Result<Releases, Box<dyn Error>> {
    let runs = summary::load_runs(list)?;
    let variations = variations(&runs);
    let thresholds = variations
        .iter()
        .filter_map(|((task, model), variation)| {
            Some(Threshold {
                task: task.clone(),
                model: model.clone(),
                trials: variation.trials,
                log_cost_deviation: variation.deviation()?,
                pairs: PLANNED_PAIRS,
                cost_ratio: cost_threshold(Some(variation), PLANNED_PAIRS)?,
            })
        })
        .collect();
    Ok(Releases {
        schema: SCHEMA,
        thresholds,
        comparisons: runs
            .iter()
            .filter_map(|run| compare_run(run, &variations))
            .collect(),
    })
}

/// Uses the arm that release runs compare: the tools with the installed rules.
/// Release runs are left out, so that no run sets its own threshold.
fn variations(runs: &[LoadedRun]) -> Variations {
    let mut variations = Variations::new();
    for run in runs {
        if run.kind != Kind::Main || run.releases.is_some() {
            continue;
        }
        let costs: Option<Vec<f64>> = run
            .records
            .values()
            .filter_map(|arms| arms.get(&Arm::TokensaveGuided))
            .filter(|record| record.outcome != HARNESS_ERROR)
            .map(|record| record.metrics.cost_usd.filter(|cost| *cost > 0.0))
            .collect();
        let logs: Vec<f64> = costs.unwrap_or_default().iter().map(|c| c.ln()).collect();
        if logs.len() >= 2 {
            variations
                .entry((run.task.clone(), run.model.clone()))
                .or_default()
                .add(&logs);
        }
    }
    variations
}

fn compare_run(run: &LoadedRun, variations: &Variations) -> Option<Release> {
    let releases = run.releases.as_ref()?;
    let compared = run.compared_pairs().into_iter().find(|pairs| {
        (pairs.reference, pairs.treatment) == (Arm::TokensavePrevious, Arm::TokensaveGuided)
    })?;
    let left_out = compared.left_out_count();
    let pairs = compared.usable;
    let passes = |test: fn(&(&Record, &Record)) -> bool| pairs.iter().filter(|p| test(p)).count();
    let previous_passed = passes(|(previous, _)| summary::passed(previous));
    let candidate_passed = passes(|(_, candidate)| summary::passed(candidate));
    let only_previous = passes(|(a, b)| summary::passed(a) && !summary::passed(b));
    let only_candidate = passes(|(a, b)| !summary::passed(a) && summary::passed(b));
    let mcnemar_p = (!pairs.is_empty())
        .then(|| stats::mcnemar_exact(only_previous as u64, only_candidate as u64));
    let cost = summary::ratio(&pairs, |record| record.metrics.cost_usd);
    let key = (run.task.clone(), run.model.clone());
    let threshold = cost_threshold(variations.get(&key), pairs.len());
    Some(Release {
        file: run.file.clone(),
        task: run.task.clone(),
        model: run.model.clone(),
        previous: releases.previous.clone(),
        candidate: releases.candidate.clone(),
        pairs: pairs.len(),
        left_out,
        previous_passed,
        candidate_passed,
        mcnemar_p,
        pass_result: PassResult::new(previous_passed, candidate_passed, mcnemar_p),
        cost,
        cost_threshold: threshold,
        cost_result: CostResult::new(cost.as_ref(), threshold),
        note: run.note.clone(),
    })
}

const INTRODUCTION: &str = "\
# Release comparison

Compares a candidate TokenSave release with the previous one on pinned tasks. This page is
generated from the published records. Do not edit it. After adding a run, list its files in
[`runs.json`](runs.json) and run:

```sh
tokensave-bench agent releases --runs benchmarks/agent-pilot/runs.json > benchmarks/agent-pilot/RELEASES.md
tokensave-bench agent releases --runs benchmarks/agent-pilot/runs.json --format json > benchmarks/agent-pilot/releases.json
```

`agent run --previous-tokensave BINARY` makes the records. It runs native tools and both
releases, each with the rules text that it installs. It calls a paid model, so a person starts
it after its budget is approved. CI only builds this page from committed records and has no
login. The results are for information and never fail a check.

## Results
";

const NOTES: &str = "
- **Cost ratio:** the candidate divided by the previous release, over all pairs, with a 95%
  interval. Below 1.00, the candidate cost less.
- **Regression** in cost: the whole interval is above 1.00 and the ratio reaches the threshold.
- **Inconclusive:** the interval includes 1.00 but also reaches the threshold, so the run cannot
  rule out a regression of that size.
- **Regression** in passes: the candidate passed less often, with an exact McNemar p below 0.05.
  With 20 pairs this needs at least 6 pairs that only the previous release passed.
- No result is corrected for the number of tasks.
";

const THRESHOLD_NOTES: &str = "
## Cost thresholds

The threshold is the smallest increase that a run finds in four of five cases. It comes from how
much the cost of the TokenSave arm with rules varied between trials of the same task and model in
the main runs. A task and model without such a run have no threshold. Release runs do not set
thresholds.

| Task | Model | Trials | Spread of log cost | Threshold with 20 pairs |
|---|---|---:|---:|---:|
";

impl Releases {
    pub(super) fn markdown(&self) -> Result<String, std::fmt::Error> {
        let mut out = String::from(INTRODUCTION);
        if self.comparisons.is_empty() {
            out.push_str("\nNo release run is published yet.\n");
        } else {
            out.push_str(
                "\n| Task | Model | Run | Previous | Candidate | Pairs | Passed, candidate vs \
                 previous | McNemar p | Pass result | Cost ratio | Threshold | Cost result |\n\
                 |---|---|---|---|---|---:|---:|---:|---|---:|---:|---|\n",
            );
        }
        for release in &self.comparisons {
            let pairs = match release.left_out {
                0 => release.pairs.to_string(),
                left_out => format!("{} ({left_out} left out)", release.pairs),
            };
            writeln!(
                out,
                "| `{}` | {} | {} | {} | {} | {} | {} vs {} | {} | {} | {} | {} | {} |",
                release.task,
                summary::model_name(&release.model),
                summary::link(&release.file),
                release.previous,
                release.candidate,
                pairs,
                release.candidate_passed,
                release.previous_passed,
                summary::p_value(release.mcnemar_p),
                release.pass_result.text(),
                summary::interval(release.cost.as_ref()),
                summary::number(release.cost_threshold, 2),
                release.cost_result.text(),
            )?;
        }
        out.push_str(NOTES);
        for release in &self.comparisons {
            if let Some(note) = &release.note {
                writeln!(out, "- {}: {note}", summary::link(&release.file))?;
            }
        }
        out.push_str(THRESHOLD_NOTES);
        for threshold in &self.thresholds {
            writeln!(
                out,
                "| `{}` | {} | {} | {:.2} | {:.2} |",
                threshold.task,
                summary::model_name(&threshold.model),
                threshold.trials,
                threshold.log_cost_deviation,
                threshold.cost_ratio,
            )?;
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cost(low: f64, mean: f64, high: f64) -> stats::RatioInterval {
        stats::RatioInterval { mean, low, high }
    }

    #[test]
    fn cost_results_need_both_the_interval_and_the_threshold() {
        let threshold = Some(1.25);
        for (interval, expected) in [
            (cost(1.1, 1.3, 1.5), CostResult::Regression),
            (cost(1.05, 1.1, 1.2), CostResult::HigherBelowThreshold),
            (cost(0.7, 0.8, 0.9), CostResult::Lower),
            (cost(0.9, 1.0, 1.2), CostResult::NoRegressionShown),
            (cost(0.9, 1.1, 1.3), CostResult::Inconclusive),
            // A high ratio alone is not a regression.
            (cost(0.9, 1.4, 2.2), CostResult::Inconclusive),
        ] {
            assert_eq!(
                CostResult::new(Some(&interval), threshold),
                expected,
                "{interval:?}"
            );
        }
        assert_eq!(CostResult::new(None, threshold), CostResult::NoData);
        let higher = cost(1.1, 1.3, 1.5);
        assert_eq!(
            CostResult::new(Some(&higher), None),
            CostResult::NoThreshold
        );
    }

    #[test]
    fn only_a_clear_drop_in_passes_is_a_regression() {
        let result = |previous, candidate, only_previous, only_candidate| {
            let p = stats::mcnemar_exact(only_previous, only_candidate);
            PassResult::new(previous, candidate, Some(p))
        };
        assert_eq!(result(20, 14, 6, 0), PassResult::Regression);
        assert_eq!(result(20, 15, 5, 0), PassResult::NoRegressionShown);
        assert_eq!(result(14, 20, 0, 6), PassResult::NoRegressionShown);
        assert_eq!(PassResult::new(0, 0, None), PassResult::NoData);
    }

    #[test]
    fn variation_is_pooled_within_runs() {
        let mut variation = Variation::default();
        assert_eq!(cost_threshold(Some(&variation), 20), None);
        // Different means must not add to the spread.
        variation.add(&[0.0, 2.0]);
        variation.add(&[10.0, 12.0]);
        assert_eq!(variation.trials, 4);
        assert!((variation.deviation().unwrap() - 2.0_f64.sqrt()).abs() < 1e-12);
        assert_eq!(cost_threshold(None, 20), None);
        assert_eq!(cost_threshold(Some(&variation), 1), None);
    }

    #[test]
    fn published_runs_give_thresholds() {
        let list = Path::new(env!("CARGO_MANIFEST_DIR")).join("benchmarks/agent-pilot/runs.json");
        let releases = compare(&list).unwrap();
        assert!(!releases.thresholds.is_empty());
        for threshold in &releases.thresholds {
            assert!(threshold.cost_ratio > 1.0, "{threshold:?}");
        }
        assert!(releases
            .markdown()
            .unwrap()
            .contains("helix-home-path-callers"));
    }
}
