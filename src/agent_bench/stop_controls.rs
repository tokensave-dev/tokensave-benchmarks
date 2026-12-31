//! Negative controls for processes that stay after a session or a grader. The
//! model never runs, and the controls signal only runners that they started.

use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};
use std::{env, fs, thread};

use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use tempfile::TempDir;

use super::first_process::FirstProcess;
use super::leak_controls::{leaked_task, login, pilot, HELD_OUT};
use super::sandbox::{Confinement, Sandbox};
use super::{run_agent, Session};
use crate::isolation::IsolatedEnv;
use crate::shutdown;

/// Variables of a runner that a control starts: its trial and what runs in it.
const TRIAL: &str = "TOKENSAVE_BENCH_CONTROL_TRIAL";
const WORK: &str = "TOKENSAVE_BENCH_CONTROL_WORK";

const LIMIT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq)]
enum Work {
    Grader,
    Session,
}

/// A shell script that leaves a busy writer in a process group and a session of
/// its own. The writer has the trial in its arguments, so that it can be found,
/// and also ends with the trial.
fn writer(trial: &Path) -> String {
    format!(
        "setsid sh -c 'while echo x >> beat; do :; done' writer {} >/dev/null 2>&1 & \
         while [ ! -s beat ]; do :; done; ",
        trial.display()
    )
}

/// Runs a grader's command or a session that starts a writer and then does `end`.
async fn work(kind: Work, trial: &Path, end: &str, limit: Duration) {
    let env = IsolatedEnv::new("balanced").unwrap();
    let script = writer(trial) + end;
    match kind {
        Work::Grader => {
            let sandbox = Sandbox::new(Confinement::Bubblewrap, &env, trial);
            let mut command = sandbox.command("sh", &env, trial);
            command.args(["-c", &script]);
            sandbox.output(command, limit).await.unwrap();
        }
        Work::Session => {
            let programs = TempDir::new().unwrap();
            let task = leaked_task(Path::new("."), String::new(), String::new(), HELD_OUT);
            let mut pilot = pilot(programs.path(), task, &script, Confinement::Bubblewrap);
            pilot.timeout_seconds = limit.as_secs();
            run_agent(&pilot, &env, trial, &login(), Session::default())
                .await
                .unwrap();
        }
    }
}

/// Whether a process has a process namespace of its own, and thus one number
/// there and one here. Bubblewrap's outer process does not. It holds nothing of
/// the sandbox and may exit a moment later.
fn is_sandboxed(process: &Path) -> bool {
    let status = fs::read_to_string(process.join("status")).unwrap_or_default();
    status
        .lines()
        .find_map(|line| line.strip_prefix("NSpid:"))
        .is_some_and(|numbers| numbers.split_whitespace().count() > 1)
}

/// The processes in a sandbox with the trial in their arguments. Those that the
/// sandbox starts with have it too.
fn processes(trial: &Path) -> Vec<String> {
    let trial = trial.display().to_string();
    let mut found = Vec::new();
    for entry in fs::read_dir("/proc").unwrap() {
        let process = entry.unwrap().path();
        // It may have ended since. Other entries are not processes.
        if let Ok(arguments) = fs::read(process.join("cmdline")) {
            let arguments = String::from_utf8_lossy(&arguments).replace('\0', " ");
            if arguments.contains(&trial) && is_sandboxed(&process) {
                found.push(arguments.chars().take(40).collect());
            }
        }
    }
    found
}

/// What is left of a trial's processes, and whether anything still writes.
fn left(trial: &Path) -> Vec<String> {
    let size = || fs::metadata(trial.join("beat")).unwrap().len();
    // First, because the search takes longer than many processes stay.
    let before = size();
    let mut left = processes(trial);
    thread::sleep(Duration::from_millis(20));
    if size() > before {
        left.push("something writes to the trial".into());
    }
    left
}

fn has_started(trial: &Path) -> bool {
    fs::metadata(trial.join("beat")).is_ok_and(|beat| beat.len() > 0)
}

/// The runner that [`start_runner`] starts. Does nothing in a normal test run.
#[tokio::test(flavor = "multi_thread")]
async fn runner_of_a_control() {
    let (Some(trial), Ok(kind)) = (env::var_os(TRIAL), env::var(WORK)) else {
        return;
    };
    let kind = [Work::Grader, Work::Session]
        .into_iter()
        .find(|work| format!("{work:?}") == kind)
        .unwrap();
    let run = async {
        work(kind, Path::new(&trial), "sleep 60", 2 * LIMIT).await;
        Ok(())
    };
    // As `main` does it.
    shutdown::until_interrupted(run).await.unwrap_err();
}

/// Starts a runner of its own, which keeps its temporary files in `scratch`.
fn start_runner(kind: Work, trial: &Path, scratch: &Path) -> Child {
    Command::new(env::current_exe().unwrap())
        .args(["--exact", "agent_bench::stop_controls::runner_of_a_control"])
        .env(TRIAL, trial)
        .env(WORK, format!("{kind:?}"))
        .env("TMPDIR", scratch)
        .stdout(Stdio::null())
        .spawn()
        .unwrap()
}

/// Sends a signal to a new runner while its sandbox is busy, and waits for its
/// end.
fn stopped_runner(kind: Work, trial: &Path, signal: Signal) -> ExitStatus {
    let scratch = TempDir::new().unwrap();
    let mut runner = start_runner(kind, trial, scratch.path());
    let started = Instant::now();
    while !has_started(trial) && started.elapsed() < LIMIT {
        thread::sleep(Duration::from_millis(5));
    }
    kill(Pid::from_raw(runner.id().try_into().unwrap()), signal).unwrap();
    runner.wait().unwrap()
}

/// A session that goes on without its runner spends money.
#[test]
fn nothing_outlives_a_stopped_runner() {
    let mut survivors = Vec::new();
    for kind in [Work::Grader, Work::Session] {
        for signal in [Signal::SIGKILL, Signal::SIGINT, Signal::SIGTERM] {
            let trial = TempDir::new().unwrap();
            let status = stopped_runner(kind, trial.path(), signal);
            assert!(has_started(trial.path()), "{kind:?} did not start");
            if signal == Signal::SIGKILL {
                // Nobody is left who could wait for the kernel.
                let killed = Instant::now();
                while !processes(trial.path()).is_empty() && killed.elapsed().as_secs() < 5 {
                    thread::sleep(Duration::from_millis(5));
                }
            } else {
                assert!(status.success(), "the runner did not stop in order");
            }
            let left = left(trial.path());
            if !left.is_empty() {
                survivors.push((kind, signal, left));
            }
        }
    }
    assert!(survivors.is_empty(), "{survivors:#?}");
}

fn children(process: u32) -> Vec<u32> {
    let Ok(threads) = fs::read_dir(format!("/proc/{process}/task")) else {
        return Vec::new();
    };
    threads
        .filter_map(|thread| fs::read_to_string(thread.ok()?.path().join("children")).ok())
        .flat_map(|children| {
            let children = children.split_whitespace().map(str::parse);
            children.collect::<Result<Vec<_>, _>>().unwrap()
        })
        .collect()
}

/// While Bubblewrap sets up a sandbox, it does not yet end with the runner. This
/// stops it there until the runner is gone. A session starts in the same way, but
/// the script that replaces Claude Code ends as soon as nobody reads its output.
#[test]
fn nothing_starts_without_its_runner() {
    let mut started = 0;
    for _ in 0..10 {
        let (trial, scratch) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let mut runner = start_runner(Work::Grader, trial.path(), scratch.path());
        let begun = Instant::now();
        let first = loop {
            assert!(begun.elapsed() < LIMIT, "no sandbox");
            if let Some(first) = find_first_bwrap(runner.id()) {
                break first;
            }
        };
        kill(first, Signal::SIGSTOP).unwrap();
        // Enough for a runner that lets the program start right away.
        thread::sleep(Duration::from_millis(20));
        runner.kill().unwrap();
        runner.wait().unwrap();
        let idle = FirstProcess::open(first.as_raw()).unwrap();
        let _ = kill(first, Signal::SIGCONT);
        thread::sleep(Duration::from_millis(100));
        started += usize::from(has_started(trial.path()) && !left(trial.path()).is_empty());
        // Ends the idle Bubblewrap process.
        drop(idle);
    }
    assert_eq!(started, 0);
}

/// Finds Bubblewrap's namespaced first process under `runner`, skipping the
/// guardian process sitting between the runner and outer Bubblewrap.
fn find_first_bwrap(runner: u32) -> Option<Pid> {
    let mut frontier = children(runner);
    while let Some(pid) = frontier.pop() {
        let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
        let is_bwrap = status
            .lines()
            .any(|line| line.strip_prefix("Name:\t") == Some("bwrap"));
        let is_namespaced = status
            .lines()
            .find_map(|line| line.strip_prefix("NSpid:"))
            .is_some_and(|numbers| numbers.split_whitespace().count() > 1);
        if is_bwrap && is_namespaced {
            return Some(Pid::from_raw(pid.try_into().ok()?));
        }
        frontier.extend(children(pid));
    }
    None
}

fn descendants(root: u32) -> Vec<u32> {
    let mut all = Vec::new();
    let mut frontier = children(root);
    while let Some(pid) = frontier.pop() {
        all.push(pid);
        frontier.extend(children(pid));
    }
    all
}

/// Processes whose command line mentions `trial`, including outer and inner
/// `bwrap` processes that have not entered a PID namespace or started their
/// program yet.
fn processes_for_trial(trial: &Path) -> Vec<String> {
    let trial = trial.display().to_string();
    let mut found = Vec::new();
    for entry in fs::read_dir("/proc").unwrap() {
        let process = entry.unwrap().path();
        if let Ok(arguments) = fs::read(process.join("cmdline")) {
            let arguments = String::from_utf8_lossy(&arguments).replace('\0', " ");
            if arguments.contains(&trial) {
                found.push(arguments.chars().take(80).collect());
            }
        }
    }
    found
}

/// Killing the runner during the first milliseconds of Bubblewrap startup must
/// leave zero `bwrap` or sandboxed processes behind, and `bwrap` itself must
/// not carry the session login token.
#[test]
fn no_bwrap_outlives_early_sigkill() {
    let token = login().value.to_string_lossy().into_owned();
    let mut survivors = Vec::new();
    let mut bwrap_with_token = 0usize;
    let mut bwrap_seen = 0usize;
    for attempt in 0..200_u64 {
        let kind = if attempt % 2 == 0 {
            Work::Session
        } else {
            Work::Grader
        };
        let (trial, scratch) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let mut runner = start_runner(kind, trial.path(), scratch.path());
        let begun = Instant::now();
        let tree_pids = loop {
            let spawned = descendants(runner.id());
            if spawned.iter().any(|pid| {
                fs::read_to_string(format!("/proc/{pid}/status"))
                    .is_ok_and(|status| status.lines().any(|line| line == "Name:\tbwrap"))
            }) || begun.elapsed() > Duration::from_secs(5)
            {
                break spawned;
            }
            thread::yield_now();
        };
        if !tree_pids.is_empty() {
            bwrap_seen += 1;
        }
        for pid in &tree_pids {
            let is_bwrap = fs::read_to_string(format!("/proc/{pid}/status"))
                .is_ok_and(|status| status.lines().any(|line| line == "Name:\tbwrap"));
            if !is_bwrap {
                continue;
            }
            if let Ok(environ) = fs::read(format!("/proc/{pid}/environ")) {
                if environ
                    .windows(token.len())
                    .any(|window| window == token.as_bytes())
                {
                    bwrap_with_token += 1;
                }
            }
        }
        // Spread kills from 0 to ~5 ms across Bubblewrap's startup sequence.
        let delay = Duration::from_micros((attempt % 50) * 100);
        if !delay.is_zero() {
            thread::sleep(delay);
        }
        kill(
            Pid::from_raw(runner.id().try_into().unwrap()),
            Signal::SIGKILL,
        )
        .unwrap();
        runner.wait().unwrap();
        let killed = Instant::now();
        while !processes_for_trial(trial.path()).is_empty()
            && killed.elapsed() < Duration::from_secs(5)
        {
            thread::sleep(Duration::from_millis(5));
        }
        let remaining = processes_for_trial(trial.path());
        if !remaining.is_empty() {
            survivors.push((attempt, kind, delay, remaining));
        }
    }
    assert!(bwrap_seen > 0, "never observed Bubblewrap starting");
    assert_eq!(bwrap_with_token, 0, "bwrap environment held login token");
    assert!(survivors.is_empty(), "{survivors:#?}");
}

/// Another branch of a `select!` can end the work at any time.
#[tokio::test]
async fn nothing_outlives_dropped_work() {
    let mut survivors = Vec::new();
    for _ in 0..20 {
        for kind in [Work::Grader, Work::Session] {
            let trial = TempDir::new().unwrap();
            let started = async {
                while !has_started(trial.path()) {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            };
            tokio::select! {
                () = work(kind, trial.path(), "sleep 60", LIMIT) => panic!("it was not dropped"),
                () = started => {}
            }
            let left = left(trial.path());
            if !left.is_empty() {
                survivors.push((kind, left));
            }
        }
    }
    assert!(survivors.is_empty(), "{survivors:#?}");
}

#[tokio::test]
async fn nothing_outlives_the_time_limit() {
    for kind in [Work::Grader, Work::Session] {
        let trial = TempDir::new().unwrap();
        work(kind, trial.path(), "sleep 60", Duration::from_secs(1)).await;
        assert_eq!(left(trial.path()), [""; 0], "{kind:?}");
    }
}

/// The sandbox must be empty when the runner goes on, not a moment later.
#[tokio::test]
async fn nothing_outlives_the_end_of_the_work() {
    let mut late = [0, 0, 0];
    for _ in 0..100 {
        for (kind, late) in [Work::Grader, Work::Session].into_iter().zip(&mut late) {
            let trial = TempDir::new().unwrap();
            work(kind, trial.path(), "", LIMIT).await;
            *late += usize::from(!left(trial.path()).is_empty());
        }
        // A command of the runner's own, such as Git in a finished checkout.
        let env = IsolatedEnv::new("balanced").unwrap();
        let trial = TempDir::new().unwrap();
        let sandbox = Sandbox::new(Confinement::Bubblewrap, &env, trial.path());
        let mut command = sandbox.command("sh", &env, trial.path());
        command.args(["-c", &writer(trial.path())]);
        assert!(sandbox.output_now(command).unwrap().status.success());
        late[2] += usize::from(!left(trial.path()).is_empty());
    }
    assert_eq!(late, [0; 3], "graders, sessions and commands of the runner");
}
