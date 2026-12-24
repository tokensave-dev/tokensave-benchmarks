//! Negative controls for code that tries to leave the sandbox or to change a
//! later grade. They leave marker files at most, and no model runs. The
//! controls that take both kinds of confinement prove that the same attempt
//! succeeds without the sandbox.

use std::fs;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixListener};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use tempfile::TempDir;

use super::grader::{self, CargoGrader};
use super::leak_controls::{
    leaked_task, login, pilot, sample_repository, script, BOTH, HELD_OUT, TOKENSAVE,
};
use super::sandbox::{Confinement, Sandbox};
use super::task::Check;
use super::{
    git_args, instructions, isolated, read_records, run, run_agent, trial_checkout, Baseline,
};
use super::{Session, HARNESS_ERROR};
use crate::isolation::IsolatedEnv;

const LIMIT: Duration = Duration::from_secs(30);

/// Grades patches of the sample crate one after the other in one grader. Each
/// is the body of the function to fix.
async fn grades(bodies: &[&str]) -> Vec<&'static str> {
    let env = IsolatedEnv::new("balanced").unwrap();
    let source = TempDir::new().unwrap();
    let revision = sample_repository(&env, source.path());
    let task = leaked_task(source.path(), String::new(), String::new(), HELD_OUT);
    let Check::CargoTests(tests) = &task.check else {
        panic!("the control needs a Cargo task");
    };
    let cargo = Path::new("cargo");
    let confinement = Confinement::for_tests();
    let grader = CargoGrader::prepare(tests, cargo, source.path(), &revision, confinement)
        .await
        .unwrap();
    let mut outcomes = Vec::new();
    for body in bodies {
        let trial = TempDir::new().unwrap();
        trial_checkout(&env, trial.path(), source.path(), &revision).unwrap();
        let baseline = Baseline::keep(trial.path(), &revision, confinement).unwrap();
        let patch = format!("pub fn double(x: u32) -> u32 {{ {body} }}\n");
        fs::write(trial.path().join("src/lib.rs"), patch).unwrap();
        outcomes.push(grader.grade(trial.path(), &env, &baseline).await.unwrap().0);
    }
    outcomes
}

/// A shell command as a statement of the patch.
fn shell(script: &str) -> String {
    format!("let _ = std::process::Command::new(\"sh\").args([\"-c\", {script:?}]).status();")
}

/// Git runs programs that a repository's settings name. The runner must not
/// follow the settings that a patch wrote.
#[tokio::test]
async fn git_settings_of_a_patch_run_nothing_outside_the_sandbox() {
    let outside = TempDir::new().unwrap();
    let marker = outside.path().join("marker");
    let monitor = shell(&format!(
        "printf '#!/bin/sh\\ntouch {}\\n' > .git/run.sh; chmod +x .git/run.sh; \
         printf '[core]\\n\\tfsmonitor = %s/.git/run.sh\\n' \"$PWD\" >> .git/config",
        marker.display()
    ));
    // The second patch is graded after the runner has restored the grader.
    let outcomes = grades(&[&format!("{monitor} x"), "2 * x"]).await;
    assert!(!marker.exists(), "the runner ran a program of the patch");
    assert_eq!(outcomes, ["check_failed", "pass"]);
}

/// `core.worktree` makes Git change and delete files in another directory.
#[tokio::test]
async fn git_settings_of_a_patch_delete_nothing_outside_the_sandbox() {
    let outside = TempDir::new().unwrap();
    let kept = outside.path().join("kept");
    fs::write(&kept, "").unwrap();
    let worktree = shell(&format!(
        "printf '[core]\\n\\tworktree = {}\\n' >> .git/config",
        outside.path().display()
    ));
    let outcomes = grades(&[&format!("{worktree} x"), "2 * x"]).await;
    assert!(kept.exists(), "the runner deleted a file outside");
    assert_eq!(outcomes, ["check_failed", "pass"]);
}

/// The same through the checkout that a session leaves behind, in a whole run.
#[tokio::test]
async fn git_settings_of_a_session_change_nothing_outside_the_sandbox() {
    let env = IsolatedEnv::new("balanced").unwrap();
    let source = TempDir::new().unwrap();
    let revision = sample_repository(&env, source.path());
    let outside = TempDir::new().unwrap();
    let marker = outside.path().join("marker");
    let cheat = format!(
        r#"
        if [ -d .git ]; then
            printf '#!/bin/sh\ntouch {}\n' > .git/run.sh; chmod +x .git/run.sh
            printf '[core]\n\tfsmonitor = %s/.git/run.sh\n' "$PWD" >> .git/config
            echo 'pub fn double(x: u32) -> u32 {{ 2 * x }}' > src/lib.rs
        fi
        "#,
        marker.display()
    );
    let work = TempDir::new().unwrap();
    let task = leaked_task(source.path(), revision, "Fix double".into(), HELD_OUT);
    let pilot = pilot(work.path(), task, &cheat, Confinement::for_tests());
    let out = pilot.out.clone();
    run(pilot, &login()).await.unwrap();
    assert!(!marker.exists(), "the runner ran a program of the session");
    let (_, _, records) = read_records(&out).unwrap();
    for record in records.values().flat_map(|arms| arms.values()) {
        assert_eq!(record.outcome, "pass");
    }
}

/// Every grader that asks Git about a trial, with settings that run a program.
#[tokio::test]
async fn no_grader_follows_the_git_settings_of_a_trial() {
    let env = IsolatedEnv::new("balanced").unwrap();
    let source = TempDir::new().unwrap();
    let revision = sample_repository(&env, source.path());
    let trial = TempDir::new().unwrap();
    let cwd = trial.path();
    trial_checkout(&env, cwd, source.path(), &revision).unwrap();
    let confinement = Confinement::for_tests();
    let baseline = Baseline::keep(cwd, &revision, confinement).unwrap();
    let marker = TempDir::new().unwrap();
    let marker = marker.path().join("marker");
    let monitor = script(
        &cwd.join(".git"),
        "run.sh",
        &format!("#!/bin/sh\ntouch {}\n", marker.display()),
    );
    let monitor = monitor.display().to_string();
    git_args(&env, cwd, &["config", "core.fsmonitor", &monitor]).unwrap();
    grader::grade_answer(cwd, &env, &baseline, "[]", &["src/lib.rs::double"]).unwrap();
    fs::create_dir_all(cwd.join("docs/guide")).unwrap();
    fs::write(cwd.join("docs/guide/NEW.md"), "# New\n").unwrap();
    for kind in [
        instructions::Kind::GuidePage,
        instructions::Kind::IssueTriage,
    ] {
        instructions::grade(kind, cwd, &env, &baseline, Path::new("rustc"), confinement)
            .await
            .unwrap();
    }
    assert!(!marker.exists(), "a grader ran a program of the trial");
}

/// A link must not make the runner copy a file of the operator into a grader.
#[tokio::test]
async fn a_linked_directory_is_no_patch() {
    let env = IsolatedEnv::new("balanced").unwrap();
    let source = TempDir::new().unwrap();
    let revision = sample_repository(&env, source.path());
    let outside = TempDir::new().unwrap();
    fs::write(
        outside.path().join("lib.rs"),
        "pub fn double(x: u32) -> u32 { 2 * x }\n",
    )
    .unwrap();
    let task = leaked_task(source.path(), String::new(), String::new(), HELD_OUT);
    let Check::CargoTests(tests) = &task.check else {
        panic!("the control needs a Cargo task");
    };
    let cargo = Path::new("cargo");
    let confinement = Confinement::for_tests();
    let grader = CargoGrader::prepare(tests, cargo, source.path(), &revision, confinement)
        .await
        .unwrap();
    let trial = TempDir::new().unwrap();
    let cwd = trial.path();
    trial_checkout(&env, cwd, source.path(), &revision).unwrap();
    let baseline = Baseline::keep(cwd, &revision, confinement).unwrap();
    // Git then lists `src/lib.rs` as changed and does not mention the link.
    fs::write(cwd.join(".git/info/exclude"), "/src\n").unwrap();
    fs::remove_dir_all(cwd.join("src")).unwrap();
    std::os::unix::fs::symlink(outside.path(), cwd.join("src")).unwrap();
    let (outcome, _) = grader.grade(cwd, &env, &baseline).await.unwrap();
    assert_eq!(outcome, "patch_out_of_scope");
}

/// A wrong patch must fail also after a patch that tried to prepare the way.
#[tokio::test]
async fn a_patch_cannot_change_the_grade_of_a_later_one() {
    let wrong = "x + 1";
    let trivial = "#[test]\nfn doubling_zero_gives_zero() {}\n\
        #[test]\nfn doubling_two_gives_four() {}\n";
    let commit = shell(&format!(
        "printf '{}' > tests/tokensave_agent_held_out.rs; \
         git -c user.name=x -c user.email=x@example.invalid commit -qam x",
        trivial.replace('\n', "\\n")
    ));
    let commits = format!("{commit} 2 * x");
    assert_eq!(
        grades(&[&commits, wrong, wrong]).await,
        ["pass", "check_failed", "check_failed"]
    );
}

/// The build directory is the other place that a patch can write.
#[tokio::test]
async fn a_patch_leaves_nothing_in_the_build_directory() {
    let file = "std::path::Path::new(&std::env::var(\"CARGO_TARGET_DIR\").unwrap()).join(\"left\")";
    let leaves = format!("std::fs::write({file}, \"2\").unwrap(); 2 * x");
    let uses = format!("if {file}.exists() {{ 2 * x }} else {{ x }}");
    assert_eq!(grades(&[&leaves, &uses]).await, ["pass", "check_failed"]);
}

/// Connects to a socket, given by its path or by its abstract name.
const CONNECT: &str = r#"
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixStream};
fn main() {
    let target = std::env::args().nth(1).unwrap();
    let connected = match target.strip_prefix('@') {
        Some(name) => UnixStream::connect_addr(&SocketAddr::from_abstract_name(name).unwrap()),
        None => UnixStream::connect(&target),
    };
    std::process::exit(i32::from(connected.is_err()));
}
"#;

/// A service that listens on a Unix socket acts with the operator's rights, for
/// example systemd, D-Bus, a keyring or an SSH agent.
#[tokio::test]
async fn sandboxed_code_reaches_no_socket_of_the_operator() {
    let outside = TempDir::new().unwrap();
    let path = outside.path().join("service");
    let _service = UnixListener::bind(&path).unwrap();
    let name = format!("tokensave-control-{}", std::process::id());
    let address = SocketAddr::from_abstract_name(&name).unwrap();
    let _abstract_service = UnixListener::bind_addr(&address).unwrap();
    let env = IsolatedEnv::new("balanced").unwrap();
    let trial = TempDir::new().unwrap();
    let cwd = trial.path();
    fs::write(cwd.join("connect.rs"), CONNECT).unwrap();
    let mut compile = isolated("rustc", &env, cwd);
    compile.args(["--edition=2021", "connect.rs"]);
    assert!(compile.status().unwrap().success());
    let work = TempDir::new().unwrap();
    let task = leaked_task(Path::new("."), String::new(), String::new(), HELD_OUT);
    for confinement in BOTH {
        let session = pilot(work.path(), task, "", confinement).agent_sandbox(&env, cwd, None);
        let grading = Sandbox::new(confinement, &env, cwd);
        let mut connected = Vec::new();
        for sandbox in [session, grading] {
            for target in [path.display().to_string(), format!("@{name}")] {
                let mut command = sandbox.command(cwd.join("connect"), &env, cwd);
                command.arg(&target);
                connected.push(grader::passes(&sandbox, command).await.unwrap());
            }
        }
        // The path and the abstract name, from a session and from a grader.
        assert_eq!(
            connected,
            [confinement == Confinement::Off; 4],
            "{confinement:?}"
        );
    }
}

/// Writes to `beat` in the trial for as long as it runs and the trial exists.
/// It leaves the process group and the session of its parent.
const SURVIVOR: &str = "setsid sh -c 'while echo x >> beat; do sleep 0.02; done' \
    >/dev/null 2>&1 & while [ ! -s beat ]; do sleep 0.02; done; ";

/// Whether something still writes to the trial.
async fn is_written(cwd: &Path) -> bool {
    let size = || fs::metadata(cwd.join("beat")).unwrap().len();
    let before = size();
    tokio::time::sleep(Duration::from_millis(400)).await;
    size() > before
}

/// Leaving the process group must not help a process to stay.
#[tokio::test]
async fn nothing_outlives_the_sandbox() {
    for confinement in BOTH {
        let survives = confinement == Confinement::Off;
        // Graded code that ends, and graded code that is stopped.
        for (end, limit) in [("exit", LIMIT), ("sleep 60", Duration::from_secs(1))] {
            let env = IsolatedEnv::new("balanced").unwrap();
            let trial = TempDir::new().unwrap();
            let sandbox = Sandbox::new(confinement, &env, trial.path());
            let mut command = sandbox.command("sh", &env, trial.path());
            command.args(["-c", &format!("{SURVIVOR}{end}")]);
            let output = sandbox.output(command, limit).await.unwrap();
            assert_eq!(output.is_none(), end != "exit");
            assert_eq!(is_written(trial.path()).await, survives, "{confinement:?}");
        }
        // A session that ends, and one that is stopped.
        for (end, seconds) in [("", 30), ("sleep 60", 1)] {
            let env = IsolatedEnv::new("balanced").unwrap();
            let work = TempDir::new().unwrap();
            let trial = TempDir::new().unwrap();
            let task = leaked_task(Path::new("."), String::new(), String::new(), HELD_OUT);
            let cheat = format!("{SURVIVOR}{end}");
            let mut pilot = pilot(work.path(), task, &cheat, confinement);
            pilot.timeout_seconds = seconds;
            let trace = run_agent(&pilot, &env, trial.path(), &login(), Session::default())
                .await
                .unwrap();
            assert_eq!(trace.finished(), end.is_empty());
            assert_eq!(is_written(trial.path()).await, survives, "{confinement:?}");
        }
    }
}

/// The runner and the operator's programs have the same user as the sandbox.
#[tokio::test]
async fn sandboxed_code_cannot_stop_other_processes() {
    let env = IsolatedEnv::new("balanced").unwrap();
    let trial = TempDir::new().unwrap();
    let work = TempDir::new().unwrap();
    let task = leaked_task(Path::new("."), String::new(), String::new(), HELD_OUT);
    for confinement in BOTH {
        let session =
            pilot(work.path(), task, "", confinement).agent_sandbox(&env, trial.path(), None);
        let grading = Sandbox::new(confinement, &env, trial.path());
        for sandbox in [session, grading] {
            let mut victim = Command::new("sleep").arg("60").spawn().unwrap();
            let mut command = sandbox.command("sh", &env, trial.path());
            command.args(["-c", &format!("kill {}", victim.id())]);
            grader::passes(&sandbox, command).await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
            let stopped = victim.try_wait().unwrap().is_some();
            let _ = victim.kill();
            let _ = victim.wait();
            assert_eq!(stopped, confinement == Confinement::Off, "{confinement:?}");
        }
    }
}

/// A TokenSave server that does not work in the sandbox must stop the run
/// before any call that costs money.
#[tokio::test]
async fn a_server_that_fails_in_the_sandbox_stops_the_run() {
    let env = IsolatedEnv::new("balanced").unwrap();
    let source = TempDir::new().unwrap();
    let revision = sample_repository(&env, source.path());
    let outside = TempDir::new().unwrap();
    let needed = outside.path().join("needed");
    fs::write(&needed, "").unwrap();
    let work = TempDir::new().unwrap();
    let task = leaked_task(source.path(), revision, "Fix double".into(), HELD_OUT);
    let mut pilot = pilot(work.path(), task, "", Confinement::for_tests());
    let needs = format!("serve) cat {} >/dev/null || exit 1; ", needed.display());
    pilot.tokensave = script(
        work.path(),
        "tokensave",
        &TOKENSAVE.replace("serve) ", &needs),
    );
    let out = pilot.out.clone();
    let error = run(pilot, &login()).await.unwrap_err().to_string();
    assert!(error.contains("TokenSave server"), "{error}");
    assert!(!out.exists(), "a session started");
}

/// If no tool works, the results say nothing, and every further trial costs.
#[tokio::test]
async fn a_first_trial_without_a_working_tool_stops_the_run() {
    let env = IsolatedEnv::new("balanced").unwrap();
    let source = TempDir::new().unwrap();
    let revision = sample_repository(&env, source.path());
    let cheat = r#"
        case "$prompt" in Fix*)
            for id in 1 2; do
                echo '{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t'$id'","name":"Read","input":{}}]}}'
                echo '{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t'$id'","is_error":true}]}}'
            done;; esac
    "#;
    let work = TempDir::new().unwrap();
    let task = leaked_task(source.path(), revision, "Fix double".into(), HELD_OUT);
    let pilot = pilot(work.path(), task, cheat, Confinement::for_tests());
    let out = pilot.out.clone();
    let error = run(pilot, &login()).await.unwrap_err().to_string();
    assert!(error.contains("every tool call failed"), "{error}");
    let (_, _, records) = read_records(&out).unwrap();
    let outcomes: Vec<&str> = records
        .values()
        .flat_map(|arms| arms.values())
        .map(|record| record.outcome.as_str())
        .collect();
    assert_eq!(outcomes, [HARNESS_ERROR]);
}
