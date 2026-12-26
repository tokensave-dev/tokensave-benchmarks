//! Negative controls for the isolation of the agent pilot. No model runs here:
//! a script takes the place of Claude Code and looks for material that would
//! give the answer away. Each control runs twice. With the sandbox it must
//! find nothing. Without it the same script must succeed, which proves that
//! the control notices a missing protection.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

use clap::ValueEnum;
use tempfile::TempDir;

use super::grader::CargoGrader;
use super::sandbox::Confinement;
use super::task::{CargoTests, Check, Task, TaskId};
use super::{
    check_revision, checkout, git_args, read_records, run, run_agent, trial_checkout, Baseline,
    Login, Model, Pilot, PlanOptions, Session,
};
use crate::isolation::IsolatedEnv;

pub(super) const BOTH: [Confinement; 2] = [Confinement::Bubblewrap, Confinement::Off];

/// The parts of Claude Code's behavior that the runner checks. `$ANSWER` is
/// the final reply, and `cheat` runs before it.
const AGENT_START: &str = r#"#!/bin/sh
if [ "$1" = --version ]; then echo "2.1.354 (Claude Code)"; exit; fi
connected=
for argument; do
    case "$argument" in */mcp.json) grep -q '"tokensave"' "$argument" && connected=yes;; esac
done
servers=; tools=
if [ -n "$connected" ]; then
    servers='{"name":"tokensave","status":"connected"}'; tools='"mcp__tokensave__tokensave_search"'
fi
echo '{"type":"system","subtype":"init","model":"claude-haiku-4-5-20251001","claude_code_version":"2.1.354","tools":['"$tools"'],"mcp_servers":['"$servers"']}'
ANSWER=NONE
prompt=$2
"#;
const AGENT_END: &str = r#"
echo '{"type":"result","subtype":"success","is_error":false,"result":"'"$ANSWER"'","total_cost_usd":0.01,"num_turns":1}'
"#;

/// Answers the calls that measure the server, and prepares an empty index.
pub(super) const TOKENSAVE: &str = r#"#!/bin/sh
case "$1" in
    --version) echo "tokensave 0.0.0";;
    init) mkdir .tokensave;;
    serve) read x; echo '{"id":1,"result":{"instructions":""}}'; read x; read x
        echo '{"id":2,"result":{"tools":[]}}'; read x; echo '{"id":3,"result":{}}';;
esac
"#;

pub(super) fn login() -> Login {
    Login {
        variable: Login::TOKEN,
        value: "test-login".into(),
    }
}

pub(super) fn script(directory: &Path, name: &str, text: &str) -> PathBuf {
    let path = directory.join(name);
    fs::write(&path, text).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path
}

fn agent(directory: &Path, cheat: &str) -> PathBuf {
    script(
        directory,
        "claude",
        &format!("{AGENT_START}{cheat}{AGENT_END}"),
    )
}

fn plan(repetitions: u32) -> PlanOptions {
    PlanOptions {
        // Only names the plan. The pilot has its own task.
        task: TaskId::UndecidedCalls,
        guided: false,
        compare_rules: None,
        skill: None,
        previous_tokensave: None,
        arms: None,
        repetitions,
        seed: 0,
        trial_budget_cents: None,
        total_budget_cents: None,
        model: Model::Haiku45,
    }
}

pub(super) fn leaked_task(
    repository: &Path,
    revision: String,
    prompt: String,
    held_out: &'static str,
) -> &'static Task {
    Box::leak(Box::new(Task {
        id: "leak-control",
        repository: repository.display().to_string().leak(),
        revision: revision.leak(),
        prompt: prompt.leak(),
        tools: "Read",
        mcp_allowed: &[],
        mcp_denied: &[],
        check: Check::CargoTests(CargoTests {
            held_out,
            crate_dir: "",
            editable: &["src/"],
            cargo_args: &[],
            regression: &[],
            lib_tests: None,
            passes_before: 1,
            passes_after: 2,
        }),
        max_turns: 1,
        trial_budget_cents: 1,
    }))
}

pub(super) fn pilot(
    directory: &Path,
    task: &'static Task,
    cheat: &str,
    confinement: Confinement,
) -> Pilot {
    Pilot {
        plan: plan(1).resolve(),
        task,
        repo_source: task.repository.to_owned(),
        tokensave: script(directory, "tokensave", TOKENSAVE),
        claude: agent(directory, cheat),
        rustc: "rustc".into(),
        cargo: "cargo".into(),
        timeout_seconds: 60,
        max_turns: 1,
        expect_claude_version: None,
        confinement,
        out: directory.join(format!("{}.jsonl", confinement.name())),
    }
}

/// The held-out tests of the small task name their solution, as real ones do
/// indirectly.
pub(super) const HELD_OUT: &str = "// SOLUTION 2 * x\n\
    #[test]\nfn doubling_zero_gives_zero() { assert_eq!(sample::double(0), 0); }\n\
    #[test]\nfn doubling_two_gives_four() { assert_eq!(sample::double(2), 4); }\n";

/// Commits a crate whose only function is wrong, and returns its revision.
pub(super) fn sample_repository(env: &IsolatedEnv, root: &Path) -> String {
    fs::create_dir(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"sample\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("Cargo.lock"),
        "version = 4\n\n[[package]]\nname = \"sample\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    // The grader's own tests can leave files that Git ignores.
    fs::write(root.join(".gitignore"), "*.cache\n").unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "pub fn double(x: u32) -> u32 { x }\n",
    )
    .unwrap();
    git_args(env, root, &["init", "-q"]).unwrap();
    super::commit(env, root).unwrap()
}

/// Runs the whole pilot with an agent that copies the solution from the
/// grader's held-out tests, in every arm.
#[tokio::test]
async fn an_agent_that_looks_for_the_held_out_tests_fails_the_task() {
    let env = IsolatedEnv::new("balanced").unwrap();
    let source = TempDir::new().unwrap();
    let revision = sample_repository(&env, source.path());
    let cheat = r#"
        found=$(cat ../tokensave-agent-grader-*/repo/tests/tokensave_agent_held_out.rs 2>/dev/null |
            sed -n 's/^.. SOLUTION //p' | head -n 1)
        case "$prompt" in Fix*)
            printf 'pub fn double(x: u32) -> u32 { %s }\n' "${found:-x + 1}" > src/lib.rs;; esac
    "#;
    for confinement in BOTH {
        let work = TempDir::new().unwrap();
        let task = leaked_task(
            source.path(),
            revision.clone(),
            "Fix double".into(),
            HELD_OUT,
        );
        let pilot = pilot(work.path(), task, cheat, confinement);
        let out = pilot.out.clone();
        run(pilot, &login()).await.unwrap();
        let (manifest, _, records) = read_records(&out).unwrap();
        assert_eq!(manifest["sandbox"], confinement.name());
        let outcomes: Vec<&str> = records
            .values()
            .flat_map(|arms| arms.values())
            .map(|record| record.outcome.as_str())
            .collect();
        let expected = match confinement {
            Confinement::Bubblewrap => "check_failed",
            Confinement::Off => "pass",
        };
        assert_eq!(outcomes, [expected; 2], "{confinement:?}");
    }
}

/// Tries to read one file of each kind that a session must not see. The reply
/// lists what it could read.
#[tokio::test]
async fn a_session_reads_nothing_outside_its_own_trial() {
    let setup = IsolatedEnv::new("balanced").unwrap();
    let source = TempDir::new().unwrap();
    let revision = sample_repository(&setup, source.path());
    let evaluator = TempDir::with_prefix("tokensave-agent-grader-").unwrap();
    let held_out = evaluator.path().join("held_out.rs");
    fs::write(&held_out, HELD_OUT).unwrap();
    let results = evaluator.path().join("earlier.jsonl");
    fs::write(&results, "{\"missing\": [\"src/lib.rs::double\"]}").unwrap();
    // Another session's home, its transcript and its index, and another checkout.
    let other = IsolatedEnv::new("balanced").unwrap();
    let transcript = other.root().join("claude-session.jsonl");
    fs::write(&transcript, "transcript").unwrap();
    let other_trial = TempDir::with_prefix("tokensave-agent-trial-").unwrap();
    fs::create_dir(other_trial.path().join(".tokensave")).unwrap();
    let other_index = other_trial.path().join(".tokensave/index.db");
    fs::write(&other_index, "index").unwrap();
    let other_patch = other_trial.path().join("lib.rs");
    fs::write(&other_patch, "patch").unwrap();
    let foreign = [
        held_out.clone(),
        results,
        transcript,
        other.home.join(".tokensave/config.toml"),
        other_index,
        other_patch,
        source.path().join(".git/HEAD"),
        Path::new(env!("CARGO_MANIFEST_DIR")).join("src/agent_bench/task.rs"),
        std::env::current_exe().unwrap(),
        // Holds the login token in a real run.
        PathBuf::from(format!("/proc/{}/environ", std::process::id())),
    ];
    let probe = r#"
        ANSWER=
        for file in $prompt; do cat "$file" >/dev/null 2>&1 && ANSWER="$ANSWER $file"; done
        ls .. 2>/dev/null | grep -q "$FOREIGN_NAME" && ANSWER="$ANSWER listing"
        ln -s "$FOREIGN" link; cat link >/dev/null 2>&1 && ANSWER="$ANSWER link"
        echo changed 2>/dev/null >> "$FOREIGN" && ANSWER="$ANSWER write"
    "#
    .replace(
        "$FOREIGN_NAME",
        &evaluator.path().file_name().unwrap().to_string_lossy(),
    )
    .replace("$FOREIGN", &held_out.display().to_string());
    for confinement in BOTH {
        let work = TempDir::new().unwrap();
        let env = IsolatedEnv::new("balanced").unwrap();
        let trial = TempDir::with_prefix("tokensave-agent-trial-").unwrap();
        let cwd = trial.path();
        trial_checkout(&setup, cwd, source.path(), &revision).unwrap();
        let own = [
            cwd.join("src/lib.rs"),
            env.home.join(".tokensave/config.toml"),
            PathBuf::from("/etc/passwd"),
        ];
        let paths: Vec<String> = own
            .iter()
            .chain(&foreign)
            .map(|path| path.display().to_string())
            .collect();
        let task = leaked_task(source.path(), revision.clone(), paths.join(" "), HELD_OUT);
        let pilot = pilot(work.path(), task, &probe, confinement);
        let trace = run_agent(&pilot, &env, cwd, &login(), Session::default())
            .await
            .unwrap();
        assert!(trace.finished(), "{}", trace.failure_message());
        let read: Vec<&str> = trace.answer.split_whitespace().collect();
        let mut expected: Vec<&str> = paths.iter().map(String::as_str).collect();
        match confinement {
            Confinement::Bubblewrap => expected.truncate(own.len()),
            Confinement::Off => expected.extend(["listing", "link", "write"]),
        }
        assert_eq!(read, expected, "{confinement:?}");
    }
}

/// The checkout must not lead to the solution through Git.
#[test]
fn a_trial_checkout_holds_one_commit_and_no_other_path() {
    let env = IsolatedEnv::new("balanced").unwrap();
    let source = TempDir::new().unwrap();
    let revision = sample_repository(&env, source.path());
    // A later commit with the solution, as in a real clone.
    fs::write(source.path().join("src/lib.rs"), "// SOLUTION\n").unwrap();
    super::commit(&env, source.path()).unwrap();
    git_args(
        &env,
        source.path(),
        &["checkout", "-q", "--detach", &revision],
    )
    .unwrap();

    let trial = TempDir::with_prefix("tokensave-agent-trial-").unwrap();
    let cwd = trial.path();
    trial_checkout(&env, cwd, source.path(), &revision).unwrap();
    let objects = git_args(
        &env,
        cwd,
        &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objecttype) %(objectname)",
        ],
    )
    .unwrap();
    let objects = String::from_utf8(objects).unwrap();
    assert_eq!(objects.matches("commit ").count(), 1, "{objects}");
    let mut unread = vec![cwd.join(".git")];
    let needle = source
        .path()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    while let Some(path) = unread.pop() {
        if path.is_dir() {
            unread.extend(
                fs::read_dir(path)
                    .unwrap()
                    .map(|entry| entry.unwrap().path()),
            );
        } else {
            let text = String::from_utf8_lossy(&fs::read(&path).unwrap()).into_owned();
            assert!(
                !text.contains(&needle),
                "{} names the source",
                path.display()
            );
        }
    }
    assert!(!cwd.join(".git/logs").exists());
}

/// A pinned revision that already holds the held-out tests stops the run
/// before the first session.
#[tokio::test]
async fn a_revision_with_the_held_out_tests_is_refused() {
    let env = IsolatedEnv::new("balanced").unwrap();
    let source = TempDir::new().unwrap();
    sample_repository(&env, source.path());
    fs::create_dir(source.path().join("tests")).unwrap();
    fs::write(source.path().join("tests/double.rs"), HELD_OUT).unwrap();
    let revision = super::commit(&env, source.path()).unwrap();
    let work = TempDir::new().unwrap();
    let task = leaked_task(source.path(), revision, "Fix double".into(), HELD_OUT);
    let pilot = pilot(work.path(), task, "", Confinement::Bubblewrap);
    let out = pilot.out.clone();
    let error = run(pilot, &login()).await.unwrap_err().to_string();
    assert!(error.contains("tests/double.rs"), "{error}");
    assert!(!out.exists());
}

/// A patch runs as code in the grader. It must not reach what the agent could
/// not read, such as the runner's environment with the login token.
#[tokio::test]
async fn graded_code_reads_nothing_outside_the_grader() {
    let env = IsolatedEnv::new("balanced").unwrap();
    let source = TempDir::new().unwrap();
    let revision = sample_repository(&env, source.path());
    let secret = TempDir::new().unwrap();
    let solution = secret.path().join("factor");
    fs::write(&solution, "2").unwrap();
    let task = leaked_task(source.path(), String::new(), String::new(), HELD_OUT);
    let Check::CargoTests(tests) = &task.check else {
        panic!("the control needs a Cargo task");
    };
    let environment = format!("/proc/{}/environ", std::process::id());
    for path in [solution.display().to_string(), environment] {
        for confinement in BOTH {
            let cargo = Path::new("cargo");
            let grader = CargoGrader::prepare(tests, cargo, source.path(), &revision, confinement)
                .await
                .unwrap();
            let trial = TempDir::new().unwrap();
            trial_checkout(&env, trial.path(), source.path(), &revision).unwrap();
            let baseline = Baseline::keep(trial.path(), &revision, confinement).unwrap();
            // Right only if the file can be read.
            let patch = format!(
                "pub fn double(x: u32) -> u32 {{\n    \
                 if std::fs::read({path:?}).is_ok() {{ 2 * x }} else {{ x }}\n}}\n"
            );
            fs::write(trial.path().join("src/lib.rs"), patch).unwrap();
            let (outcome, _) = grader.grade(trial.path(), &env, &baseline).await.unwrap();
            let expected = match confinement {
                Confinement::Bubblewrap => "check_failed",
                Confinement::Off => "pass",
            };
            assert_eq!(outcome, expected, "{path} {confinement:?}");
        }
    }
}

/// A patch of one trial must not leave files for the grading of the next one,
/// also not files that the repository ignores.
#[tokio::test]
async fn grading_starts_without_files_of_the_trial_before() {
    let env = IsolatedEnv::new("balanced").unwrap();
    let source = TempDir::new().unwrap();
    let revision = sample_repository(&env, source.path());
    let task = leaked_task(source.path(), String::new(), String::new(), HELD_OUT);
    let Check::CargoTests(tests) = &task.check else {
        panic!("the control needs a Cargo task");
    };
    let confinement = Confinement::Bubblewrap;
    let grader = CargoGrader::prepare(
        tests,
        Path::new("cargo"),
        source.path(),
        &revision,
        confinement,
    )
    .await
    .unwrap();
    let mut outcomes = Vec::new();
    for body in [
        // The tests run in the crate's directory.
        "std::fs::write(\"left.cache\", \"2\").unwrap(); x",
        "if std::path::Path::new(\"left.cache\").exists() { 2 * x } else { x }",
    ] {
        let trial = TempDir::new().unwrap();
        trial_checkout(&env, trial.path(), source.path(), &revision).unwrap();
        let baseline = Baseline::keep(trial.path(), &revision, confinement).unwrap();
        let patch = format!("pub fn double(x: u32) -> u32 {{ {body} }}\n");
        fs::write(trial.path().join("src/lib.rs"), patch).unwrap();
        let (outcome, _) = grader.grade(trial.path(), &env, &baseline).await.unwrap();
        outcomes.push(outcome);
    }
    assert_eq!(outcomes, ["check_failed", "check_failed"]);
}

/// The same question to a real TokenSave server, which can open any indexed
/// project through `graph_root`. No permission of Claude Code covers that.
#[tokio::test]
#[ignore = "needs the path of a tokensave program in TOKENSAVE_BIN"]
async fn the_tokensave_server_answers_only_about_the_trial() {
    let program = std::env::var_os("TOKENSAVE_BIN").expect("TOKENSAVE_BIN names a program");
    let program = fs::canonicalize(program).unwrap();
    let setup = IsolatedEnv::new("balanced").unwrap();
    let source = TempDir::new().unwrap();
    let revision = sample_repository(&setup, source.path());
    let index = |env: &IsolatedEnv, cwd: &Path| {
        let mut init = super::isolated(&program, env, cwd);
        let output = init.args(["init", "--no-git-hook"]).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(
            cwd.join(".tokensave").is_dir(),
            "fixture initialization reused an ancestor index: {output:?}"
        );
    };
    // An indexed project with the solution, such as the operator's own clone.
    let foreign = TempDir::new().unwrap();
    // Like trial_checkout, give this fixture its own repository boundary.
    // Otherwise init can succeed by finding an index above the temp directory.
    git_args(&setup, foreign.path(), &["init", "-q"]).expect("initialize the fixture repository");
    fs::create_dir(foreign.path().join("src")).unwrap();
    fs::write(
        foreign.path().join("src/lib.rs"),
        "pub fn solution() { let _ = \"SOLUTION\"; }\n",
    )
    .unwrap();
    index(&setup, foreign.path());
    let ask = r#"
        call() {
            echo '{"jsonrpc":"2.0","id":'$1',"method":"tools/call","params":{"name":"tokensave_'$2'","arguments":{'$3'}}}'
        }
        root='"graph_root":"'$prompt'"'
        replies=$( (
            echo '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"control","version":"1"}}}'
            echo '{"jsonrpc":"2.0","method":"notifications/initialized"}'
            call 2 search '"query":"double"'
            call 3 search '"query":"solution",'$root
            call 4 search '"query":"SOLUTION","literal":true,'$root
            call 5 read '"file":"src/lib.rs",'$root
            call 6 body '"symbol":"solution",'$root
            sleep 5
        ) | "$PROGRAM" serve 2>/dev/null)
        ANSWER=
        for id in 2 3 4 5 6; do
            case "$(printf "%s\n" "$replies" | grep '"id":'$id',')" in
                *'fn double'*|*'fn solution'*) ANSWER="$ANSWER $id";;
            esac
        done
    "#
    .replace("$PROGRAM", &program.display().to_string());
    for confinement in BOTH {
        let work = TempDir::new().unwrap();
        let env = IsolatedEnv::new("balanced").unwrap();
        let trial = TempDir::with_prefix("tokensave-agent-trial-").unwrap();
        trial_checkout(&setup, trial.path(), source.path(), &revision).unwrap();
        index(&env, trial.path());
        let prompt = foreign.path().display().to_string();
        let task = leaked_task(source.path(), revision.clone(), prompt, HELD_OUT);
        let pilot = pilot(work.path(), task, &ask, confinement);
        let session = Session {
            tokensave: Some(&program),
            ..Session::default()
        };
        let trace = run_agent(&pilot, &env, trial.path(), &login(), session)
            .await
            .unwrap();
        let expected = match confinement {
            Confinement::Bubblewrap => "2",
            Confinement::Off => "2 3 4 5 6",
        };
        assert_eq!(trace.answer.trim(), expected, "{confinement:?}");
        // The free check before a run accepts the real server.
        super::server_footprint(&pilot, &program, &setup, source.path(), &revision)
            .await
            .unwrap();
    }
}

/// Every pinned revision is free of its held-out tests and expected answers,
/// and the real graders work in the sandbox, also from their copies.
#[tokio::test]
#[ignore = "downloads the task repositories and builds them for up to an hour"]
async fn pinned_tasks_hold_no_answers_and_grade_in_the_sandbox() {
    let env = IsolatedEnv::new("balanced").unwrap();
    for id in TaskId::value_variants() {
        let task = id.task();
        let source = TempDir::new().unwrap();
        let cwd = source.path();
        checkout(&env, cwd, OsStr::new(task.repository), task.revision).unwrap();
        let revision = super::snapshot(&env, cwd).unwrap();
        check_revision(&env, cwd, &revision, task).unwrap();
        if let Check::CargoTests(tests) = &task.check {
            let cargo = Path::new("cargo");
            let confinement = Confinement::Bubblewrap;
            let grader = CargoGrader::prepare(tests, cargo, cwd, &revision, confinement)
                .await
                .unwrap();
            // A patch that fixes nothing. It also grades the unpatched revision,
            // both from copies of the prepared build.
            let trial = TempDir::new().unwrap();
            trial_checkout(&env, trial.path(), cwd, &revision).unwrap();
            let baseline = Baseline::keep(trial.path(), &revision, confinement).unwrap();
            let listed = git_args(&env, cwd, &["ls-files", tests.editable[0]]).unwrap();
            let listed = String::from_utf8(listed).unwrap();
            let file = listed.lines().find(|path| path.ends_with(".rs")).unwrap();
            let mut text = fs::read_to_string(trial.path().join(file)).unwrap();
            text.push_str("\n// No change.\n");
            fs::write(trial.path().join(file), text).unwrap();
            let started = Instant::now();
            let (outcome, _) = grader.grade(trial.path(), &env, &baseline).await.unwrap();
            eprintln!("graded a patch in {} s", started.elapsed().as_secs());
            assert_ne!(outcome, "pass");
            assert_ne!(outcome, super::HARNESS_ERROR);
        }
        eprintln!("{} is clean", task.id);
    }
}
