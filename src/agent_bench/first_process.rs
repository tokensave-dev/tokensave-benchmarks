//! Starts Bubblewrap so that the runner can stop its sandbox at any time.
//!
//! The first process of a sandbox has its own process namespace. When it ends,
//! the kernel ends every other process in there, and only then counts the first
//! one as ended. A pidfd refers to exactly that process, so the runner can both
//! kill the sandbox and wait until it is empty. Bubblewrap itself exits a
//! moment earlier.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::sync::LazyLock;
use std::time::{Duration, Instant};
use std::{fs, thread};

use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use serde_json::Value;

/// How long the processes of a sandbox may take to end after they are killed.
const STOP_LIMIT_MS: libc::c_int = 30_000;

/// How long to wait for a sandbox to be ready before its program may start anyway.
const READY_LIMIT: Duration = Duration::from_secs(1);

/// Holds the two file numbers that Bubblewrap gets in its arguments. While the
/// runner uses them, no other file of a starting process can have them.
static NUMBERS: LazyLock<io::Result<[File; 2]>> =
    LazyLock::new(|| Ok([File::open("/dev/null")?, File::open("/dev/null")?]));

/// The number on which Bubblewrap names the first process, and the one on which
/// it waits before it starts the program. It refuses the invalid ones that it
/// gets if the runner has no file left.
fn numbers() -> [RawFd; 2] {
    NUMBERS
        .as_ref()
        .map_or([-1, -1], |files| files.each_ref().map(AsRawFd::as_raw_fd))
}

/// The options that [`start`] needs.
pub(super) fn options() -> [String; 4] {
    let [info, gate] = numbers().map(|number| number.to_string());
    ["--info-fd".into(), info, "--block-fd".into(), gate]
}

/// The first process of a sandbox. Dropping it empties the sandbox.
pub(super) struct FirstProcess(OwnedFd);

/// Starts a Bubblewrap command with [`options`]. Its program runs only once the
/// runner has hold of the sandbox. Without a first process, Bubblewrap has
/// failed by itself, and the program does not run.
pub(super) fn start<T>(
    mut command: Command,
    spawn: impl FnOnce(Command) -> io::Result<T>,
) -> io::Result<(T, Option<FirstProcess>)> {
    let (mut info, info_writer) = io::pipe()?;
    let (gate, mut opener) = io::pipe()?;
    // Open in both directions, Bubblewrap itself keeps the pipe from ending. If
    // the runner is killed now, the program must not start: nobody would stop it.
    // An idle Bubblewrap process stays then.
    let own_gate = File::options()
        .read(true)
        .write(true)
        .open(format!("/proc/self/fd/{}", gate.as_raw_fd()))?;
    let files = [OwnedFd::from(info_writer), OwnedFd::from(own_gate)];
    let numbers = numbers();
    let pass_on = move || {
        for (file, number) in files.iter().zip(numbers) {
            // SAFETY: the call takes only numbers. In this new process, `number`
            // is a copy of a file in `NUMBERS`, which nothing here uses.
            if unsafe { libc::dup2(file.as_raw_fd(), number) } == -1 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    };
    // SAFETY: between the start of the process and its program, the closure only
    // calls `dup2`, which is allowed there, and takes no memory and no lock.
    unsafe { command.pre_exec(pass_on) };
    // This also drops the command, and with it the runner's copies of the files.
    let started = spawn(command)?;
    let mut text = String::new();
    info.read_to_string(&mut text)?;
    if text.is_empty() {
        return Ok((started, None));
    }
    let info: Value = serde_json::from_str(&text)?;
    let pid = info["child-pid"]
        .as_i64()
        .and_then(|pid| i32::try_from(pid).ok())
        .filter(|pid| *pid > 0)
        .ok_or_else(|| io::Error::other("Bubblewrap did not name the first process"))?;
    let Some(first) = FirstProcess::open(pid)? else {
        return Ok((started, None));
    };
    wait_until_ready(pid);
    opener.write_all(b"!")?;
    Ok((started, Some(first)))
}

/// Waits until Bubblewrap has set up the sandbox, which takes some milliseconds.
/// `--die-with-parent` binds the first process only after that, so opening the
/// gate earlier would let the program start although the runner is gone. Less
/// than a millisecond is left between the gate and the binding.
/// Bubblewrap gives up its capabilities right before the gate, except for root.
fn wait_until_ready(pid: i32) {
    let started = Instant::now();
    while started.elapsed() < READY_LIMIT {
        // Without a status, the process has already ended.
        let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
        let capabilities = status
            .lines()
            .find_map(|line| line.strip_prefix("CapEff:"))
            .unwrap_or_default();
        if capabilities.trim().bytes().all(|digit| digit == b'0') {
            return;
        }
        thread::sleep(Duration::from_micros(200));
    }
}

impl FirstProcess {
    /// Takes hold of a process that waits for the runner. `None` if it has
    /// already ended.
    pub(super) fn open(pid: i32) -> io::Result<Option<Self>> {
        // SAFETY: the call takes only numbers and returns a new file or an error.
        let file = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        if let Some(file) = RawFd::try_from(file).ok().filter(|file| *file >= 0) {
            // SAFETY: the kernel has just opened this file for this caller alone.
            return Ok(Some(Self(unsafe { OwnedFd::from_raw_fd(file) })));
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            return Ok(None);
        }
        // It would wait forever.
        let _ = kill(Pid::from_raw(pid), Signal::SIGKILL);
        Err(error)
    }

    /// Kills the sandbox and waits until it is empty, which usually takes a few
    /// milliseconds. It blocks the thread, so that a destructor can use it.
    pub(super) fn end(&self) -> io::Result<()> {
        let file = self.0.as_raw_fd();
        let no_details = std::ptr::null::<libc::siginfo_t>();
        // SAFETY: the kernel accepts no details, and reads no other memory.
        let sent = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                file,
                libc::SIGKILL,
                no_details,
                0,
            )
        };
        if sent != 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ESRCH) {
                return Err(error);
            }
        }
        let mut ended = libc::pollfd {
            fd: file,
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            // SAFETY: the pointer refers to one valid entry for the whole call.
            match unsafe { libc::poll(&mut ended, 1, STOP_LIMIT_MS) } {
                1 => return Ok(()),
                0 => return Err(io::Error::other("processes of a sandbox did not end")),
                _ => {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::Interrupted {
                        return Err(error);
                    }
                }
            }
        }
    }
}

impl Drop for FirstProcess {
    fn drop(&mut self) {
        if let Err(error) = self.end() {
            eprintln!("cannot stop a sandbox: {error}");
        }
    }
}
