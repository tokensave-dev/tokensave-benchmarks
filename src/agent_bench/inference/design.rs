//! Determine the comparison family before looking at trial outcomes.

use std::collections::BTreeSet;

use clap::ValueEnum;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::super::instructions;
use super::super::sandbox::Confinement;
use super::super::summary::LoadedRun;
use super::super::task::{Check, TaskId};
use super::super::{Arm, Model, PilotResult, Record, Trial};

pub(super) struct Design {
    pub arms: BTreeSet<Arm>,
    pub pairs: usize,
    pub blocker: Option<&'static str>,
}

// Reconstruct even arms entirely missing from the schedule and observations.
// The runner records paths to optional inputs only through their manifests.
fn planned_arms(run: &LoadedRun) -> PilotResult<Vec<Arm>> {
    let manifest = &run.manifest;
    let plan = &manifest["plan"];
    if TaskId::from_str(&run.task, false)
        .is_ok_and(|id| matches!(id.task().check, Check::Instructions(_)))
    {
        return Ok(vec![Arm::MonolithicInstructions, Arm::SplitInstructions]);
    }
    if !manifest["candidate_rules"].is_null() {
        return Ok(vec![Arm::TokensaveGuided, Arm::TokensaveCandidate]);
    }
    if !manifest["previous_release"].is_null() {
        return Ok(vec![
            Arm::Baseline,
            Arm::TokensaveGuided,
            Arm::TokensavePrevious,
        ]);
    }
    if !plan["arms"].is_null() {
        return Ok(serde_json::from_value(plan["arms"].clone())?);
    }
    let mut arms = vec![Arm::Baseline, Arm::Tokensave];
    if plan["guided"] == true {
        arms.push(Arm::TokensaveGuided);
    }
    if !manifest["skill"].is_null() {
        arms.push(Arm::TokensaveSkill);
    }
    Ok(arms)
}

pub(super) fn design(run: &LoadedRun) -> PilotResult<Design> {
    let manifest = &run.manifest;
    let schedule: Vec<Trial> = serde_json::from_value(manifest["trials"].clone())?;
    let pairs = usize::try_from(run.planned_repetitions)?;
    if !(1..=1000).contains(&pairs) {
        return Err(format!("invalid repetitions in {}", run.file.display()).into());
    }
    let planned = planned_arms(run)?;
    let mut arms: BTreeSet<Arm> = planned.iter().copied().collect();
    let scheduled_arms = schedule
        .iter()
        .map(|trial| trial.arm)
        .collect::<BTreeSet<_>>();
    let mut valid = planned.len() == arms.len() && arms == scheduled_arms;
    let plan = &manifest["plan"];
    let special = [
        !manifest["candidate_rules"].is_null(),
        !manifest["previous_release"].is_null(),
        !manifest["instructions"].is_null(),
    ];
    valid &= special.into_iter().filter(|enabled| *enabled).count() <= 1
        && plan["guided"].is_boolean()
        && (manifest["skill"].is_object() == arms.contains(&Arm::TokensaveSkill))
        && (manifest["instructions"].is_object() == arms.contains(&Arm::MonolithicInstructions))
        && (plan["arms"].is_null() || plan["guided"] == false)
        && (!special.contains(&true)
            || (plan["arms"].is_null() && plan["guided"] == false && manifest["skill"].is_null()));
    if let Some(selected) = plan["arms"].as_array() {
        for value in selected {
            arms.insert(serde_json::from_value(value.clone())?);
        }
    }
    // Keep every declared contrast in the family even on a malformed run.
    arms.extend(scheduled_arms);
    if arms.len() < 2 {
        return Err(format!("no arm contrast planned in {}", run.file.display()).into());
    }
    let expected = arms.len() * pairs;
    let scheduled: BTreeSet<_> = schedule
        .iter()
        .map(|trial| (trial.repetition, trial.arm))
        .collect();
    valid &= !run.has_exclusions()
        && schedule.len() == expected
        && scheduled.len() == expected
        && schedule
            .iter()
            .all(|trial| (trial.repetition as usize) < pairs)
        && run.records.len() == pairs
        && run
            .records
            .iter()
            .all(|(&id, row)| (id as usize) < pairs && row.keys().eq(arms.iter()));
    let blocker = if valid {
        blocker(run, &arms)
    } else {
        Some("incomplete or inconsistent plan, exclusions or trial rows")
    };
    Ok(Design {
        arms,
        pairs,
        blocker,
    })
}

fn digest(value: &Value, length: usize) -> bool {
    value
        .as_str()
        .is_some_and(|s| s.len() == length && s.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn arm_provenance(manifest: &Value, arm: Arm) -> bool {
    match arm {
        Arm::Baseline | Arm::Tokensave => true,
        Arm::TokensaveGuided => digest(&manifest["guided_rules"]["sha256"], 64),
        Arm::TokensaveCandidate => digest(&manifest["candidate_rules"]["sha256"], 64),
        Arm::TokensaveSkill => digest(&manifest["skill"]["sha256"], 64),
        Arm::TokensavePrevious => {
            let previous = &manifest["previous_release"];
            digest(&previous["sha256"], 64)
                && previous["sha256"] != manifest["tokensave_sha256"]
                && previous["version"].as_str().is_some_and(|s| !s.is_empty())
                && digest(&previous["rules"]["sha256"], 64)
        }
        Arm::MonolithicInstructions | Arm::SplitInstructions => {
            let versions = &manifest["instructions"];
            let (version, minimum) = if arm == Arm::MonolithicInstructions {
                (&versions["monolithic"], 1)
            } else {
                (&versions["split"], 2)
            };
            versions["monolithic"]["revision"] == instructions::MONOLITHIC_REVISION
                && versions["split"]["snapshot"] == manifest["snapshot_revision"]
                && digest(&version["snapshot"], 40)
                && version["files"].as_array().is_some_and(|files| {
                    files.len() >= minimum && files.iter().all(|f| digest(&f["sha256"], 64))
                })
        }
    }
}

fn consistent_outcome(record: &Record, check: &Check) -> bool {
    let trace = &record.metrics;
    if trace.service_error() {
        return false;
    }
    let outcome = record.outcome.as_str();
    if outcome == "agent_failed" {
        return !trace.finished();
    }
    if !trace.finished() || trace.failure.is_some() {
        return false;
    }
    match outcome {
        "pass" => true,
        "modified_workspace" | "missing_answer" | "malformed_answer" | "wrong_answer" => {
            matches!(check, Check::Answer(_))
        }
        "patch_out_of_scope" | "missing_patch" => !matches!(check, Check::Answer(_)),
        "check_failed" => matches!(
            check,
            Check::Patch | Check::CargoTests(_) | Check::Instructions(_)
        ),
        "grader_compile_failed" => matches!(
            check,
            Check::Patch | Check::CargoTests(_) | Check::TestWriting(_)
        ),
        "timed_out" | "fails_on_fixed" | "test_run_failed" | "misses_bug" => {
            matches!(check, Check::TestWriting(_))
        }
        _ => false,
    }
}

fn verified(preflight: Option<&Value>, instructions: bool, arms: &BTreeSet<Arm>) -> bool {
    let Some(check) = preflight else { return false };
    if !instructions {
        return check["preflight_verified"] == true && check["arm"].is_null();
    }
    let Some(checks) = check.as_array() else {
        return false;
    };
    checks.len() == arms.len()
        && arms.iter().all(|arm| {
            checks.iter().any(|entry| {
                entry["preflight_verified"] == true && entry["arm"] == serde_json::json!(arm)
            })
        })
}

fn blocker(run: &LoadedRun, arms: &BTreeSet<Arm>) -> Option<&'static str> {
    let manifest = &run.manifest;
    let Some(task) = TaskId::value_variants()
        .iter()
        .map(|id| id.task())
        .find(|task| task.id == run.task)
    else {
        return Some("unknown task");
    };
    let mut blocks = vec![
        "the task's source repository",
        "another session's home",
        "the runner with the answers",
        "the runner's environment",
    ];
    if matches!(task.check, Check::CargoTests(_)) {
        blocks.push("the held-out tests");
    }
    if manifest["sandbox"] != Confinement::Bubblewrap.name()
        || manifest["file_access"] != "checkout only"
        || !manifest["sandbox_blocks"].as_array().is_some_and(|names| {
            blocks
                .iter()
                .all(|name| names.iter().any(|entry| entry == name))
        })
    {
        return Some("strict isolation unverified");
    }
    if !verified(
        run.preflight.as_ref(),
        matches!(task.check, Check::Instructions(_)),
        arms,
    ) {
        return Some("unverified preflight");
    }
    let build = &manifest["build"];
    if manifest["repository"] != task.repository
        || manifest["revision"] != task.revision
        || manifest["prompt_sha256"] != hex::encode(Sha256::digest(task.prompt))
        || manifest["plan"]["task"] != task.id
        || !digest(&manifest["snapshot_revision"], 40)
        || !digest(&build["bench_repo_commit"], 40)
        || build["bench_repo_dirty"] != false
        || !digest(&build["cargo_lock_sha256"], 64)
        || !digest(&manifest["claude_sha256"], 64)
        || !digest(&manifest["tokensave_sha256"], 64)
        || manifest["tokensave_version"]
            .as_str()
            .is_none_or(str::is_empty)
        || !arms.iter().all(|&arm| arm_provenance(manifest, arm))
    {
        return Some("unverified source or program provenance");
    }
    let version = manifest["claude_version"]
        .as_str()
        .and_then(|s| s.split_whitespace().next());
    let model = manifest["plan"]["model"]
        .as_str()
        .and_then(|id| Model::from_str(id, false).ok());
    if version.is_none() || model.map(Model::id) != Some(run.model.as_str()) {
        return Some("unknown version or model");
    }
    for record in run.records.values().flat_map(|row| row.values()) {
        let trace = &record.metrics;
        let arm = record.trial.arm;
        if !consistent_outcome(record, &task.check)
            || trace.treatment_matches(arm) != Some(true)
            || trace.model.as_deref() != Some(&run.model)
            || trace.claude_version.as_deref() != version
            || record.index_ms.is_some() != arm.indexed()
        {
            return Some("invalid trial, model, version or treatment");
        }
    }
    None
}
