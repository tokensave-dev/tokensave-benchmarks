//! What the agents of a published run could reach outside their own trial.
//!
//! This says that a leak was possible, not that it was used. The records hold
//! no paths, so a use cannot be shown or ruled out, except that a complete read
//! of the held-out tests has a known size.

use std::collections::HashMap;

use clap::ValueEnum;
use serde::Serialize;
use serde_json::Value;

use super::instructions::Kind;
use super::sandbox::Confinement;
use super::task::{Check, TaskId};
use super::{Arm, Records};

/// Tasks with held-out tests that no longer exist. Their files are not kept.
const REMOVED_TASKS: [&str; 2] = ["helix-undo-branch-test", "ripgrep-sibling-root-test"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct Exposure {
    /// Every arm could read the held-out tests, which lay in a directory next
    /// to the checkout.
    pub(super) held_out_tests: bool,
    /// Every arm could read other files of the operator with the file tools.
    pub(super) other_files: bool,
    /// The TokenSave arms could query other indexed projects.
    pub(super) other_projects: bool,
    /// Code that an agent wrote ran in the grader with all rights of the
    /// operator, in every arm.
    pub(super) graded_code: bool,
    /// Results of `Read` with exactly the size of the task's held-out test file.
    /// `None` if the run could not read it, or if the records or the file lack
    /// what the comparison needs.
    pub(super) held_out_sized_reads: Option<usize>,
}

impl Exposure {
    pub(super) fn new(manifest: &Value, records: &Records) -> Self {
        let task = manifest["task"].as_str().unwrap_or_default();
        let check = TaskId::value_variants()
            .iter()
            .map(|id| id.task())
            .find(|known| known.id == task)
            .map(|known| &known.check);
        let held_out = match check {
            Some(Check::CargoTests(tests)) => Some(tests.held_out),
            Some(Check::TestWriting(spec)) => Some(spec.reference),
            _ => None,
        };
        let removed = REMOVED_TASKS.contains(&task);
        let runs_code = match check {
            Some(Check::Patch | Check::CargoTests(_) | Check::TestWriting(_)) => true,
            Some(Check::Instructions(kind)) => *kind == Kind::Module,
            Some(Check::Answer(_)) => false,
            None => removed,
        };
        // Older manifests lack both keys, and their runs both protections.
        let confined = manifest["sandbox"] == Confinement::Bubblewrap.name();
        let other_files = !confined && manifest["file_access"] != "checkout only";
        let held_out_tests = other_files && (held_out.is_some() || removed);
        Self {
            held_out_tests,
            other_files,
            other_projects: !confined
                && records
                    .values()
                    .flat_map(|arms| arms.keys())
                    .copied()
                    .any(Arm::indexed),
            graded_code: !confined && runs_code,
            held_out_sized_reads: held_out
                .filter(|_| held_out_tests)
                .and_then(|text| reads_of_size(records, read_bytes(text))),
        }
    }

    pub(super) fn is_possible(&self) -> bool {
        self.held_out_tests || self.other_files || self.other_projects || self.graded_code
    }
}

/// Bytes of the result when Claude Code reads a whole file: each line after its
/// number and a tab, and an empty last line. Sizes in the published records
/// match files of the task repositories exactly.
fn read_bytes(text: &str) -> u64 {
    let lines = text.split('\n').enumerate();
    let numbered: usize = lines
        .map(|(index, line)| (index + 1).to_string().len() + 1 + line.len())
        .sum();
    (numbered + text.matches('\n').count()) as u64
}

/// How many `Read` results have this size. `None` if one lacks its size.
fn reads_of_size(records: &Records, bytes: u64) -> Option<usize> {
    let mut found = 0;
    for record in records.values().flat_map(|arms| arms.values()) {
        let mut tools = HashMap::new();
        for event in &record.metrics.events {
            let call = event["call"].as_u64();
            if event["event"] == "tool_call" {
                tools.insert(call, event["tool"].as_str());
            } else if event["event"] == "tool_result"
                && event["error"] != true
                && tools.get(&call) == Some(&Some("Read"))
            {
                found += usize::from(event["text_bytes"].as_u64()? == bytes);
            }
        }
    }
    Some(found)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn records(arm: &str, events: &Value) -> Records {
        let mut metrics = serde_json::to_value(super::super::Trace::default()).unwrap();
        metrics["events"] = events.clone();
        let record = json!({"trial": {"repetition": 0, "arm": arm}, "outcome": "pass",
            "index_ms": null, "charged_cents": 0, "metrics": metrics});
        let record: super::super::Record = serde_json::from_value(record).unwrap();
        [(0, [(record.trial.arm, record)].into())].into()
    }

    #[test]
    fn a_read_result_has_numbered_lines_and_an_empty_last_one() {
        assert_eq!(read_bytes("ab\nc\n"), "1\tab\n2\tc\n3\t".len() as u64);
    }

    #[test]
    fn exposure_follows_the_protections_in_the_manifest() {
        let reads = json!([
            {"event": "tool_call", "call": 1, "tool": "Read"},
            {"event": "tool_result", "call": 1, "error": false, "text_bytes": 10},
        ]);
        let exposure = |manifest: Value, arm: &str| Exposure::new(&manifest, &records(arm, &reads));
        let old = exposure(json!({"task": "undecided-calls"}), "baseline");
        assert!(old.held_out_tests && old.other_files && !old.other_projects);
        assert!(old.graded_code);
        assert_eq!(old.held_out_sized_reads, Some(0));
        assert!(exposure(json!({"task": REMOVED_TASKS[0]}), "baseline").held_out_tests);
        // An answer task has no held-out tests, but the answers lay elsewhere.
        let search = exposure(json!({"task": "source-reader-callers"}), "tokensave");
        assert!(!search.held_out_tests && search.other_files && search.other_projects);
        assert!(!search.graded_code);
        let files = json!({"task": "undecided-calls", "file_access": "checkout only"});
        let later = exposure(files.clone(), "tokensave_guided");
        assert!(!later.held_out_tests && !later.other_files && later.other_projects);
        // Neither the file tools nor TokenSave, but the grader ran the patch.
        let graded = exposure(files.clone(), "baseline");
        assert!(graded.graded_code && graded.is_possible());
        let instructions = |task: &str| {
            let manifest = json!({"task": task, "file_access": "checkout only", "sandbox": "none"});
            exposure(manifest, "split_instructions").is_possible()
        };
        assert!(instructions("instructions-module"));
        assert!(!instructions("instructions-issue-triage"));
        let mut sandboxed = files;
        sandboxed["sandbox"] = json!("bubblewrap");
        assert!(!exposure(sandboxed, "tokensave_guided").is_possible());
    }

    #[test]
    fn a_complete_read_of_the_held_out_tests_is_found() {
        let Check::CargoTests(tests) = &TaskId::UndecidedCalls.task().check else {
            panic!("the task is graded with Cargo");
        };
        let event = |bytes: Value| {
            json!([
                {"event": "tool_call", "call": 1, "tool": "Read"},
                {"event": "tool_result", "call": 1, "error": false, "text_bytes": bytes},
            ])
        };
        let manifest = json!({"task": "undecided-calls"});
        let found = |bytes: Value| {
            Exposure::new(&manifest, &records("baseline", &event(bytes))).held_out_sized_reads
        };
        assert_eq!(found(json!(read_bytes(tests.held_out))), Some(1));
        assert_eq!(found(json!(1)), Some(0));
        assert_eq!(found(Value::Null), None);
    }
}
