//! End-to-end report fixtures use invented prices and outcomes.

use std::fs;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

use super::super::task::TaskId;
use super::super::{Model, Trace};
use super::*;

fn synthetic(pairs: usize, edit: impl FnOnce(&mut Vec<Value>)) -> PilotResult<Report> {
    let dir = TempDir::new()?;
    fs::create_dir(dir.path().join("results"))?;
    let list = dir.path().join("runs.json");
    fs::write(&list, r#"[{"file":"sample.jsonl","kind":"main"}]"#)?;
    let task = TaskId::SourceReaderCallers.task();
    let mut records = vec![
        json!({
            "schema": "tokensave-agent-pilot/1", "task": task.id, "repository": task.repository,
            "revision": task.revision, "snapshot_revision": "a".repeat(40),
            "prompt_sha256": hex::encode(Sha256::digest(task.prompt)),
            "plan": {"repetitions": pairs, "task": task.id, "model": "haiku-4-5", "guided": false,
                     "arms": ["baseline", "tokensave"]},
            "requested_model": Model::Haiku45.id(), "trials": [],
            "build": {"bench_repo_commit":"b".repeat(40), "bench_repo_dirty": false,
                      "cargo_lock_sha256":"c".repeat(64)},
            "claude_version":"1.0", "claude_sha256":"d".repeat(64),
            "tokensave_version":"2.0", "tokensave_sha256":"e".repeat(64),
            "file_access":"checkout only", "sandbox":"bubblewrap",
            "sandbox_blocks":["the task's source repository","another session's home",
                              "the runner with the answers","the runner's environment"]
        }),
        json!({"preflight_verified":true}),
    ];
    let mut trials = Vec::new();
    for repetition in 0..pairs {
        for arm in [Arm::Baseline, Arm::Tokensave] {
            let trial = json!({"arm":arm, "repetition":repetition});
            trials.push(trial.clone());
            let mut metrics = serde_json::to_value(Trace::default())?;
            metrics["exit_ok"] = json!(true);
            metrics["success_result"] = json!(true);
            metrics["claude_version"] = json!("1.0");
            metrics["model"] = json!(Model::Haiku45.id());
            metrics["connected"] = json!(arm.indexed());
            metrics["visible_tokensave_tools"] = json!(usize::from(arm.indexed()));
            metrics["cost_usd"] = json!(if arm.indexed() { 0.8 } else { 1.0 });
            records.push(json!({"trial":trial, "metrics":metrics, "outcome":"pass",
                "index_ms":arm.indexed().then_some(1), "charged_cents":100}));
        }
    }
    records[0]["trials"] = json!(trials);
    edit(&mut records);
    let lines: Vec<_> = records.iter().map(Value::to_string).collect();
    fs::write(dir.path().join("sample.jsonl"), lines.join("\n"))?;
    analyze(&list)
}

#[test]
fn improvement_requires_non_inferiority_and_strict_cost_savings() -> PilotResult<()> {
    let small = synthetic(20, |_| {})?;
    let row = &small.comparisons[0];
    assert_eq!(row.decision, Decision::Inconclusive);
    assert_eq!(row.median_cost_ratio, Some(0.8));
    let large = synthetic(100, |_| {})?;
    assert_eq!(large.comparisons[0].decision, Decision::Improved);
    for boundary in [0.90, 1.10] {
        let cost = Interval {
            low: boundary,
            high: boundary,
        };
        let pass = Interval {
            low: 0.0,
            high: 0.2,
        };
        assert_eq!(decide(&pass, Some(&cost)), Decision::Inconclusive);
    }
    let cost = Interval {
        low: 0.1,
        high: 0.2,
    };
    let pass = Interval {
        low: -0.05,
        high: 0.2,
    };
    assert_eq!(decide(&pass, Some(&cost)), Decision::Inconclusive);
    let pass = Interval {
        low: -0.2,
        high: -0.05,
    };
    assert_eq!(decide(&pass, Some(&cost)), Decision::Inconclusive);
    Ok(())
}

#[test]
fn ordinary_failures_count_and_correctness_regression_overrides_savings() -> PilotResult<()> {
    let report = synthetic(20, |rows| {
        for row in rows.iter_mut().skip(3).step_by(2) {
            row["outcome"] = json!("wrong_answer");
        }
        rows[3]["metrics"]["cost_usd"] = json!(8.0);
    })?;
    let row = &report.comparisons[0];
    assert_eq!(row.losses, 20);
    assert_eq!(row.pass_rate_difference, Some(-1.0));
    assert_eq!(row.median_cost_ratio, Some(0.8));
    assert!(row
        .geometric_mean_cost_ratio
        .is_some_and(|mean| mean > 0.89));
    assert_eq!(row.decision, Decision::Regressed);
    let higher = synthetic(20, |rows| {
        for row in rows.iter_mut().skip(3).step_by(2) {
            row["metrics"]["cost_usd"] = json!(1.2);
        }
    })?;
    assert_eq!(higher.comparisons[0].decision, Decision::Regressed);
    Ok(())
}

#[test]
fn planned_but_absent_arm_still_counts_in_the_family() -> PilotResult<()> {
    let report = synthetic(100, |rows| {
        rows[0]["plan"]["arms"] = json!(["baseline", "tokensave", "tokensave_guided"]);
    })?;
    assert_eq!(report.endpoint_alpha, Some(FAMILY_ALPHA / 6.0));
    assert_eq!(report.comparisons.len(), 3);
    assert_eq!(report.comparisons[1].usable_pairs, 0);
    assert!(report
        .comparisons
        .iter()
        .all(|row| row.decision == Decision::Inconclusive));
    assert!(synthetic(2, |rows| rows.push(rows[2].clone())).is_err());
    let implicit = synthetic(100, |rows| {
        rows[0]["plan"]["arms"] = Value::Null;
        rows[0]["plan"]["guided"] = json!(true);
    })?;
    assert_eq!(implicit.endpoint_alpha, report.endpoint_alpha);
    assert_eq!(implicit.comparisons.len(), 3);
    assert!(implicit.comparisons.iter().all(|row| row.blocker.is_some()));
    Ok(())
}

#[test]
fn explicit_subsets_have_contrasts_and_need_their_rules() -> PilotResult<()> {
    let change = |rows: &mut Vec<Value>| {
        rows[0]["plan"]["arms"] = json!(["tokensave", "tokensave_guided"]);
        for index in 2..rows.len() {
            let arm = if index % 2 == 0 {
                "tokensave"
            } else {
                "tokensave_guided"
            };
            rows[index]["trial"]["arm"] = json!(arm);
            rows[index]["index_ms"] = json!(1);
            rows[index]["metrics"]["connected"] = json!(true);
            rows[index]["metrics"]["visible_tokensave_tools"] = json!(1);
            rows[0]["trials"][index - 2]["arm"] = json!(arm);
        }
    };
    let missing = synthetic(100, change)?;
    assert_eq!(missing.comparisons.len(), 1);
    assert!(missing.comparisons[0].blocker.is_some());
    let guided = synthetic(100, |rows| {
        change(rows);
        rows[0]["guided_rules"] = json!({"sha256":"f".repeat(64)});
    })?;
    assert_eq!(guided.comparisons[0].decision, Decision::Improved);
    let skill = synthetic(100, |rows| {
        rows[0]["plan"]["arms"] = json!(["tokensave_guided", "tokensave_skill"]);
    })?;
    assert!(skill
        .comparisons
        .iter()
        .any(|row| row.reference == Arm::TokensaveGuided && row.treatment == Arm::TokensaveSkill));
    Ok(())
}

#[test]
fn ordinary_agent_timeouts_stay_in_the_pairs() -> PilotResult<()> {
    let report = synthetic(20, |rows| {
        for row in rows.iter_mut().skip(3).step_by(2) {
            row["outcome"] = json!("agent_failed");
            row["metrics"]["timed_out"] = json!(true);
            row["metrics"]["exit_ok"] = json!(false);
            row["metrics"]["success_result"] = json!(false);
        }
    })?;
    assert_eq!(report.comparisons[0].decision, Decision::Regressed);
    assert_eq!(report.comparisons[0].usable_pairs, 20);
    Ok(())
}

#[test]
fn invalid_controls_or_incomplete_rows_prevent_decisions() -> PilotResult<()> {
    let edits: &[fn(&mut Vec<Value>)] = &[
        |rows| rows[0]["sandbox"] = json!("none"),
        |rows| rows[0]["sandbox_blocks"] = Value::Null,
        |rows| rows[0]["revision"] = Value::Null,
        |rows| rows[0]["trials"][0] = rows[0]["trials"][1].clone(),
        |rows| rows[1]["preflight_verified"] = json!(false),
        |rows| rows[2]["metrics"]["connected"] = Value::Null,
        |rows| rows[3]["metrics"]["claude_version"] = json!("2"),
        |rows| rows[3]["metrics"]["model"] = json!("other"),
        |rows| rows[3]["outcome"] = json!("harness_error"),
        |rows| rows[3]["outcome"] = json!("unknown_failure"),
        |rows| rows[3]["outcome"] = json!("agent_failed"),
        |rows| rows[3]["outcome"] = json!("check_failed"),
        |rows| rows[3]["metrics"]["timed_out"] = json!(true),
        |rows| rows[3]["metrics"]["success_result"] = json!(false),
        |rows| rows[3]["metrics"]["exit_ok"] = json!(false),
        |rows| rows[3]["metrics"]["failure"] = json!({"service_error":false}),
        |rows| {
            rows[3]["outcome"] = json!("agent_failed");
            rows[3]["metrics"]["exit_ok"] = json!(false);
            rows[3]["metrics"]["failure"] = json!({"service_error":true});
        },
        |rows| rows.truncate(rows.len() - 1),
    ];
    for edit in edits {
        let report = synthetic(100, edit)?;
        let row = &report.comparisons[0];
        assert!(row.blocker.is_some());
        assert_eq!(row.decision, Decision::Inconclusive);
    }
    for price in [Value::Null, json!(0), json!(-1)] {
        let report = synthetic(100, |rows| rows[2]["metrics"]["cost_usd"] = price)?;
        let row = &report.comparisons[0];
        assert!(row.median_cost_ratio.is_none());
        assert_eq!(row.decision, Decision::Inconclusive);
    }
    Ok(())
}

#[test]
fn existing_publications_are_exploratory() -> PilotResult<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("benchmarks/agent-pilot");
    let report = analyze(&root.join("runs.json"))?;
    let legacy: Vec<_> = report
        .comparisons
        .iter()
        .filter(|row| row.file.starts_with("results/2026-12-24-release-rc8"))
        .collect();
    assert_eq!(legacy.len(), 6);
    assert!(legacy
        .iter()
        .all(|row| row.blocker.is_some() && row.decision == Decision::Inconclusive));
    assert!(report.markdown()?.contains("Geometric mean ratio"));
    Ok(())
}
