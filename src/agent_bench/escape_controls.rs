//! Negative controls for code that tries to leave the sandbox or to change a
//! later grade. They leave marker files at most, and no model runs. The
//! controls that take both kinds of confinement prove that the same attempt
//! succeeds without the sandbox.

use std::fs;
use std::os::fd::AsRawFd;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixListener};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use serde_json::json;
use tempfile::TempDir;

use super::grader::{self, CargoGrader};
use super::leak_controls::{
    leaked_task, login, pilot, sample_repository, script, BOTH, HELD_OUT, TOKENSAVE,
};
use super::sandbox::{Confinement, Sandbox};
use super::task::Check;
use super::trace::ToolCheck;
use super::{
    git_args, instructions, isolated, read_records, run, run_agent, trial_checkout, Baseline,
};
use super::{Session, Trial, HARNESS_ERROR};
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

/// Runs the pilot with an agent whose trials print the results of these calls:
/// the arm, the tool and `true` for an error. Returns the outcomes and the
/// error of the run.
async fn run_with_calls(calls: &[(&str, &str, bool)]) -> (Vec<String>, Option<String>) {
    let env = IsolatedEnv::new("balanced").unwrap();
    let source = TempDir::new().unwrap();
    let revision = sample_repository(&env, source.path());
    let mut cheat = String::from(
        "arm=baseline; [ -n \"$connected\" ] && arm=tokensave\ncase \"$prompt\" in Fix*)\n",
    );
    for (id, (arm, tool, failed)) in calls.iter().enumerate() {
        let call = json!({"type": "assistant", "message": {"content": [
            {"type": "tool_use", "id": format!("t{id}"), "name": tool, "input": {}}]}});
        let result = json!({"type": "user", "message": {"content": [
            {"type": "tool_result", "tool_use_id": format!("t{id}"), "is_error": failed}]}});
        cheat.push_str(&format!(
            "if [ $arm = {arm} ]; then echo '{call}'; echo '{result}'; fi\n"
        ));
    }
    cheat.push_str(";; esac\n");
    let work = TempDir::new().unwrap();
    let task = leaked_task(source.path(), revision, "Fix double".into(), HELD_OUT);
    let pilot = pilot(work.path(), task, &cheat, Confinement::for_tests());
    let out = pilot.out.clone();
    let error = run(pilot, &login())
        .await
        .err()
        .map(|error| error.to_string());
    let (_, _, records) = read_records(&out).unwrap();
    let outcomes = records
        .values()
        .flat_map(|arms| arms.values())
        .map(|record| record.outcome.clone())
        .collect();
    (outcomes, error)
}

const READ: &str = "Read";
const SEARCH: &str = "mcp__tokensave__tokensave_search";

/// If no tool works, the results say nothing, and every further trial costs.
#[tokio::test]
async fn a_first_trial_without_a_working_tool_stops_the_run() {
    let (outcomes, error) = run_with_calls(&[
        ("baseline", READ, true),
        ("baseline", READ, true),
        ("tokensave", READ, true),
        ("tokensave", READ, true),
    ])
    .await;
    assert!(error.is_some_and(|error| error.contains("tool call failed")));
    assert_eq!(outcomes, [HARNESS_ERROR]);
}

/// The built-in tools can work while the server does not.
#[tokio::test]
async fn a_first_trial_without_a_working_server_stops_the_run() {
    let (outcomes, error) = run_with_calls(&[
        ("tokensave", SEARCH, true),
        ("tokensave", READ, false),
        ("tokensave", SEARCH, true),
    ])
    .await;
    assert!(error.is_some_and(|error| error.contains("tool call failed")));
    assert!(outcomes.contains(&HARNESS_ERROR.to_owned()), "{outcomes:?}");
}

/// Agents sometimes ask for a file that does not exist.
#[tokio::test]
async fn one_failed_call_does_not_stop_the_run() {
    let (outcomes, error) =
        run_with_calls(&[("baseline", READ, true), ("tokensave", SEARCH, true)]).await;
    assert_eq!(error, None);
    assert_eq!(outcomes.len(), 2);
}

/// The rule must not stop a run whose tools worked, as in all published ones.
#[test]
fn no_published_run_would_have_been_stopped() {
    let results = Path::new(env!("CARGO_MANIFEST_DIR")).join("benchmarks/agent-pilot/results");
    let mut unread = vec![results];
    let mut runs = 0;
    while let Some(path) = unread.pop() {
        if path.is_dir() {
            let entries = fs::read_dir(path).unwrap();
            unread.extend(entries.map(|entry| entry.unwrap().path()));
        } else if path
            .extension()
            .is_some_and(|extension| extension == "jsonl")
        {
            let (manifest, _, records) = read_records(&path).unwrap();
            let schedule: Vec<Trial> = serde_json::from_value(manifest["trials"].clone()).unwrap();
            let mut check = ToolCheck::default();
            for trial in schedule {
                // An interrupted run has fewer records than planned.
                let record = records
                    .get(&trial.repetition)
                    .and_then(|arms| arms.get(&trial.arm));
                if let Some(record) = record {
                    let broken = check.observe(trial.arm, &record.metrics);
                    assert_eq!(broken, None, "{} {trial:?}", path.display());
                }
            }
            runs += 1;
        }
    }
    assert!(runs >= 52, "{runs}");
}

/// Files that the runner inherited when it was started, for example from a
/// shell with `9<directory`, are open in every program that it starts.
#[tokio::test]
async fn sandboxed_code_gets_no_open_file_of_the_runner() {
    let outside = TempDir::new().unwrap();
    fs::write(outside.path().join("marker"), "").unwrap();
    let directory = fs::File::open(outside.path()).unwrap();
    let descriptor = directory.as_raw_fd();
    let created = outside.path().join("created");
    let env = IsolatedEnv::new("balanced").unwrap();
    let trial = TempDir::new().unwrap();
    for confinement in BOTH {
        let sandbox = Sandbox::new(confinement, &env, trial.path());
        let mut read = false;
        // Another test can start a sandbox at any time, which closes the file for
        // every program that starts later.
        for _ in 0..20 {
            // SAFETY: `directory` keeps the descriptor open, and this only
            // changes whether programs inherit it.
            assert_eq!(unsafe { libc::fcntl(descriptor, libc::F_SETFD, 0) }, 0);
            let mut command = sandbox.command("sh", &env, trial.path());
            let open = format!("/proc/self/fd/{descriptor}");
            command.args(["-c", &format!("cat {open}/marker && touch {open}/created")]);
            read |= grader::passes(&sandbox, command).await.unwrap();
        }
        let expected = confinement == Confinement::Off;
        assert_eq!((read, created.exists()), (expected, expected));
    }
}

/// Reads a key from the keyrings of the process. The numbers of the system
/// calls depend on the architecture, so they are arguments.
const READ_KEY: &str = r#"
extern "C" { fn syscall(number: i64, ...) -> i64; }
fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let number = |index: usize| arguments[index].parse::<i64>().unwrap();
    let (kind, name) = (c"user", std::ffi::CString::new(arguments[2].as_str()).unwrap());
    let none = std::ptr::null::<u8>();
    let key = unsafe { syscall(number(0), kind.as_ptr(), name.as_ptr(), none, 0_i64) };
    let mut text = [0_u8; 16];
    // KEYCTL_READ
    let read = unsafe { syscall(number(1), 11_i64, key, text.as_mut_ptr(), 16_i64) };
    std::process::exit(i32::from(!(read == 6 && &text[..6] == b"marker")));
}
"#;

/// Processes inherit the session keyring of the operator. This uses one key in
/// a new keyring and never looks at the real one.
#[test]
fn sandboxed_code_gets_no_key_of_the_operator() {
    let read = |confinement| {
        let env = IsolatedEnv::new("balanced").unwrap();
        let trial = TempDir::new().unwrap();
        let cwd = trial.path();
        fs::write(cwd.join("read_key.rs"), READ_KEY).unwrap();
        let mut compile = isolated("rustc", &env, cwd);
        compile.args(["--edition=2021", "read_key.rs"]);
        assert!(compile.status().unwrap().success());
        let name = format!("tokensave-control-{}", std::process::id());
        let description = std::ffi::CString::new(name.as_str()).unwrap();
        let none = std::ptr::null::<libc::c_char>();
        // SAFETY: these calls read valid strings of the given length. The new
        // keyring belongs to this thread and the programs that it starts.
        let key = unsafe {
            let join = libc::KEYCTL_JOIN_SESSION_KEYRING;
            assert!(libc::syscall(libc::SYS_keyctl, join, none) > 0);
            libc::syscall(
                libc::SYS_add_key,
                c"user".as_ptr(),
                description.as_ptr(),
                c"marker".as_ptr(),
                6_usize,
                libc::KEY_SPEC_SESSION_KEYRING,
            )
        };
        assert!(key > 0);
        let sandbox = Sandbox::new(confinement, &env, cwd);
        let mut command = sandbox.command(cwd.join("read_key"), &env, cwd);
        command.args([libc::SYS_request_key, libc::SYS_keyctl].map(|number| number.to_string()));
        command.arg(&name);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(grader::passes(&sandbox, command)).unwrap()
    };
    for confinement in BOTH {
        let found = thread::spawn(move || read(confinement)).join().unwrap();
        assert_eq!(found, confinement == Confinement::Off, "{confinement:?}");
    }
}

/// The sandbox must be empty when the runner goes on, not a moment later.
#[tokio::test]
async fn the_sandbox_is_empty_when_its_command_has_ended() {
    let writer = "setsid sh -c 'while echo x >> beat; do :; done' >/dev/null 2>&1 & \
        while [ ! -s beat ]; do :; done; ";
    let env = IsolatedEnv::new("balanced").unwrap();
    let work = TempDir::new().unwrap();
    let task = leaked_task(Path::new("."), String::new(), String::new(), HELD_OUT);
    let mut late = [0, 0];
    for _ in 0..100 {
        let trial = TempDir::new().unwrap();
        let sandbox = Sandbox::new(Confinement::Bubblewrap, &env, trial.path());
        let mut command = sandbox.command("sh", &env, trial.path());
        command.args(["-c", &format!("{writer}exit")]);
        sandbox.output(command, LIMIT).await.unwrap().unwrap();
        late[0] += usize::from(grows(trial.path()));
        let trial = TempDir::new().unwrap();
        let pilot = pilot(work.path(), task, writer, Confinement::Bubblewrap);
        run_agent(&pilot, &env, trial.path(), &login(), Session::default())
            .await
            .unwrap();
        late[1] += usize::from(grows(trial.path()));
    }
    assert_eq!(late, [0, 0], "commands and sessions");
}

fn grows(cwd: &Path) -> bool {
    let size = || fs::metadata(cwd.join("beat")).unwrap().len();
    let before = size();
    thread::sleep(Duration::from_millis(20));
    size() > before
}

/// Cargo's configuration can hold registry tokens.
#[tokio::test]
async fn a_grader_sees_no_cargo_configuration() {
    let cargo = TempDir::new().unwrap();
    fs::create_dir(cargo.path().join("registry")).unwrap();
    for name in [
        "registry/crate",
        "config.toml",
        "config",
        "credentials.toml",
    ] {
        fs::write(cargo.path().join(name), "").unwrap();
    }
    let env = IsolatedEnv::new("balanced").unwrap();
    let trial = TempDir::new().unwrap();
    let sandbox = Sandbox::new(Confinement::Bubblewrap, &env, trial.path());
    let sandbox = sandbox.cargo_home(cargo.path());
    let mut seen = Vec::new();
    for name in [
        "registry/crate",
        "config.toml",
        "config",
        "credentials.toml",
    ] {
        let mut command = sandbox.command("cat", &env, trial.path());
        command.arg(cargo.path().join(name));
        seen.push(grader::passes(&sandbox, command).await.unwrap());
    }
    assert_eq!(seen, [true, false, false, false]);
}

/// The runner keeps the output of graded code in memory.
#[tokio::test]
async fn endless_output_is_stopped() {
    let env = IsolatedEnv::new("balanced").unwrap();
    let trial = TempDir::new().unwrap();
    for redirect in ["", " >&2"] {
        let sandbox = Sandbox::new(Confinement::for_tests(), &env, trial.path());
        let mut command = sandbox.command("sh", &env, trial.path());
        command
            .args(["-c", &format!("head -c 100000000 /dev/zero{redirect}")])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let output = sandbox.output(command, LIMIT).await.unwrap();
        assert!(output.is_none(), "kept the whole output");
    }
}
