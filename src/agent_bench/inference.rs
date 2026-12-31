//! Prospective paired decisions. Historical summary and release estimates stay descriptive.

mod design;
mod intervals;
#[cfg(test)]
mod tests;

use std::fmt;
use std::fmt::Write;
use std::path::{Path, PathBuf};

use serde::Serialize;

use super::summary;
use super::summary::{Kind, LoadedRun};
use super::{Arm, PilotResult, Record};
use intervals::{Interval, Power};

// Prospective policy and design scenario, independent of published results.
const FAMILY_ALPHA: f64 = 0.05;
const PASS_MARGIN: f64 = 0.05;
const CHEAPER: f64 = 0.90;
const DEARER: f64 = 1.10;
const CHEAPER_PROBABILITY: f64 = 0.8;
const LOSS_PROBABILITY: f64 = 0.01;

#[derive(Debug, Serialize)]
pub(super) struct Report {
    schema: &'static str,
    family_alpha: f64,
    endpoint_alpha: Option<f64>,
    cost_margins: [f64; 2],
    pass_margin: f64,
    assumed_cheaper_probability: f64,
    assumed_loss_probability: f64,
    comparisons: Vec<Comparison>,
}

#[derive(Debug, Serialize)]
struct Comparison {
    file: PathBuf,
    task: String,
    model: String,
    reference: Arm,
    treatment: Arm,
    planned_pairs: usize,
    usable_pairs: usize,
    blocker: Option<&'static str>,
    gains: usize,
    losses: usize,
    pass_rate_difference: Option<f64>,
    pass_rate_interval: Option<Interval>,
    non_inferiority_established: bool,
    median_cost_ratio: Option<f64>,
    median_cost_interval: Option<Interval>,
    geometric_mean_cost_ratio: Option<f64>,
    planning_power: Power,
    decision: Decision,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Decision {
    Improved,
    Regressed,
    Inconclusive,
}

fn decide(pass: &Interval, cost: Option<&Interval>) -> Decision {
    if pass.high < -PASS_MARGIN || cost.is_some_and(|ci| ci.low > DEARER) {
        Decision::Regressed
    } else if pass.low > -PASS_MARGIN && cost.is_some_and(|ci| ci.high < CHEAPER) {
        Decision::Improved
    } else {
        Decision::Inconclusive
    }
}

fn cost_ratio((a, b): &(&Record, &Record)) -> Option<f64> {
    let (a, b) = (a.metrics.cost_usd?, b.metrics.cost_usd?);
    let ratio = b / a;
    (a > 0.0 && b > 0.0 && ratio.is_finite() && ratio > 0.0).then_some(ratio)
}

fn compare(
    run: &LoadedRun,
    design: &design::Design,
    reference: Arm,
    treatment: Arm,
    alpha: f64,
) -> Comparison {
    let pairs = summary::pair_up(&run.records, reference, treatment)
        .map(|pairs| pairs.usable)
        .unwrap_or_default();
    let n = pairs.len();
    let (mut gains, mut losses) = (0, 0);
    for (a, b) in &pairs {
        match (summary::passed(a), summary::passed(b)) {
            (false, true) => gains += 1,
            (true, false) => losses += 1,
            _ => {}
        }
    }
    let pass = (n > 0).then(|| intervals::correctness(gains, losses, n, alpha));
    let mut ratios = pairs
        .iter()
        .map(cost_ratio)
        .collect::<Option<Vec<_>>>()
        .unwrap_or_default();
    ratios.sort_by(f64::total_cmp);
    let cost = intervals::median(&ratios, alpha);
    let decision = match (&pass, design.blocker) {
        (Some(ci), None) if n == design.pairs => decide(ci, cost.as_ref()),
        _ => Decision::Inconclusive,
    };
    Comparison {
        file: run.file.clone(),
        task: run.task.clone(),
        model: run.model.clone(),
        reference,
        treatment,
        planned_pairs: design.pairs,
        usable_pairs: n,
        blocker: design.blocker,
        gains,
        losses,
        pass_rate_difference: (n > 0).then(|| (gains as f64 - losses as f64) / n as f64),
        non_inferiority_established: design.blocker.is_none()
            && n == design.pairs
            && pass.as_ref().is_some_and(|ci| ci.low > -PASS_MARGIN),
        pass_rate_interval: pass,
        median_cost_ratio: (!ratios.is_empty())
            .then(|| f64::midpoint(ratios[(n - 1) / 2], ratios[n / 2])),
        median_cost_interval: cost,
        geometric_mean_cost_ratio: (!ratios.is_empty())
            .then(|| (ratios.iter().map(|r| r.ln()).sum::<f64>() / n as f64).exp()),
        planning_power: intervals::power(design.pairs, alpha),
        decision,
    }
}

pub(super) fn analyze(list: &Path) -> PilotResult<Report> {
    let runs = summary::load_runs(list)?;
    let mut designs = Vec::new();
    for run in &runs {
        if run.kind == Kind::Main {
            designs.push((run, design::design(run)?));
        }
    }
    let mut family = Vec::new();
    for (run, design) in &designs {
        // Include both legal subsets absent from the historical overview.
        let contrasts = summary::COMPARED_ARMS.into_iter().chain([
            (Arm::Tokensave, Arm::TokensaveGuided),
            (Arm::TokensaveGuided, Arm::TokensaveSkill),
        ]);
        let before = family.len();
        for (reference, treatment) in contrasts {
            if design.arms.contains(&reference) && design.arms.contains(&treatment) {
                family.push((*run, design, reference, treatment));
            }
        }
        if family.len() == before {
            return Err(format!("no supported contrast in {}", run.file.display()).into());
        }
    }
    let alpha = (!family.is_empty()).then(|| FAMILY_ALPHA / (2 * family.len()) as f64);
    let mut comparisons = Vec::new();
    if let Some(alpha) = alpha {
        for (run, design, reference, treatment) in family {
            comparisons.push(compare(run, design, reference, treatment, alpha));
        }
    }
    Ok(Report {
        schema: "tokensave-agent-inference/1",
        family_alpha: FAMILY_ALPHA,
        endpoint_alpha: alpha,
        cost_margins: [CHEAPER, DEARER],
        pass_margin: PASS_MARGIN,
        assumed_cheaper_probability: CHEAPER_PROBABILITY,
        assumed_loss_probability: LOSS_PROBABILITY,
        comparisons,
    })
}

fn estimate(point: Option<f64>, interval: Option<&Interval>) -> String {
    let value = summary::number(point, 4);
    match interval {
        Some(ci) => format!("{value} [{:.4}, {:.4}]", ci.low, ci.high),
        None => format!("{value} [unavailable]"),
    }
}

impl Report {
    pub(super) fn markdown(&self) -> Result<String, fmt::Error> {
        let mut out = String::from("# Paired agent inference\n\n");
        writeln!(
            out,
            "Bonferroni 95% simultaneous intervals cover two endpoints for each of {} planned \
             main contrasts (alpha per endpoint {}). No runs are pooled.\n",
            self.comparisons.len(),
            summary::number(self.endpoint_alpha, 8)
        )?;
        out.push_str(
            "Cost uses the median of paired treatment/reference ratios. The geometric mean is \
             descriptive. Pass difference is treatment minus reference. Improvement requires a \
             cost upper bound below 0.90 and a pass lower bound above −0.05 (non-inferiority). \
             A cost lower bound above 1.10 or a pass upper bound below −0.05 means regression. \
             Other results are inconclusive. Blocked rows are exploratory.\n\n\
             Power assumes independent pairs, complete costs, 80% of ratios strictly below 0.90, \
             1% losses, no gains and independence between endpoints. It refers to the planned \
             sample.\n\n\
             | Run | Reference → treatment | Usable/planned | Gains/losses | Pass difference [CI] \
             | Non-inferiority | Median ratio [CI] | Geometric mean ratio | Joint power \
             | Decision | Blocker |\n|---|---|---:|---:|---|---|---|---:|---:|---|---|\n",
        );
        for row in &self.comparisons {
            writeln!(
                out,
                "| {} | {} → {} | {}/{} | {}/{} | {} | {} | {} | {} | {:.2}% | {:?} | {} |",
                row.file.display(),
                summary::arm_name(row.reference),
                summary::arm_name(row.treatment),
                row.usable_pairs,
                row.planned_pairs,
                row.gains,
                row.losses,
                estimate(row.pass_rate_difference, row.pass_rate_interval.as_ref()),
                if row.non_inferiority_established {
                    "Established"
                } else {
                    "Unproven"
                },
                estimate(row.median_cost_ratio, row.median_cost_interval.as_ref()),
                summary::number(row.geometric_mean_cost_ratio, 4),
                100.0 * row.planning_power.joint,
                row.decision,
                row.blocker.unwrap_or("—")
            )?;
        }
        Ok(out)
    }
}
