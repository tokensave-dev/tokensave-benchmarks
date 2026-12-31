//! Starts Bubblewrap so that the runner can stop its sandbox at any time.
//!
//! The first process of a sandbox has its own process namespace. When it ends,
//! the kernel ends every other process in there, and only then counts the first
//! one as ended. A pidfd refers to exactly that process, so the runner can both
//! kill the sandbox and wait until it is empty. Bubblewrap itself exits a
//! moment earlier.
//!
//! Instead of blocking Bubblewrap with a read-write `--block-fd` (which keeps
//! an idle inner `bwrap` alive forever if the runner dies with `SIGKILL`), the
//! sandbox starts a tiny POSIX shell gate that reads from descriptor 9 and
//! closes it before calling `exec`. If the runner dies before opening the gate,
//! the shell sees EOF and exits immediately without running the program. Any
//! secret environment variables (such as the session login token) are sent over
//! the gate only after the sandbox is ready, so `bwrap` never holds them in its
//! own environment.
//!
//! The `--info-fd` report uses an anonymous `memfd` rather than a pipe so that
//! closing the runner's side during `SIGKILL` cannot deliver `SIGPIPE` to outer
//! `bwrap` before it wakes its inner process from the user-namespace `eventfd`.
//!
//! Bubblewrap is NOT passed `--die-with-parent`. In Bubblewrap, `--die-with-parent`
//! sets `PR_SET_PDEATHSIG` on outer `bwrap` before `clone()`, so a `SIGKILL`
//! arriving between `clone()` and `write(eventfd)` kills outer `bwrap` and leaves
//! inner `bwrap` stuck forever in `eventfd_read`. Instead, a tiny async-signal-safe
//! guardian process sits between the runner and outer `bwrap` watching a lifetime
//! pipe held by the runner. On runner `SIGKILL`, outer `bwrap` finishes waking its
//! inner process, the guardian reads `child-pid` from the `memfd` (verifying `PPid`
//! matches outer `bwrap`), sends `SIGKILL` via `pidfd_send_signal`, and reaps outer
//! `bwrap` before exiting.

use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, PermissionsExt};
#[cfg(test)]
use std::os::unix::process::CommandExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Child, Command, ExitStatus, Output};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::thread;
use std::time::{Duration, Instant};

use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use serde_json::Value;
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// How long the processes of a sandbox may take to end after they are killed.
const STOP_LIMIT_MS: libc::c_int = 30_000;

/// How long to wait for Bubblewrap to report the first process on `--info-fd`.
const INFO_LIMIT: Duration = Duration::from_secs(30);

/// How long to wait for Bubblewrap to fork the gate shell before opening the gate.
const READY_LIMIT: Duration = Duration::from_secs(5);

/// Maximum size accepted for Bubblewrap's JSON startup report.
const MAX_INFO_BYTES: u64 = 64 * 1024;

/// Maximum bytes of stderr captured when reporting a startup failure.
const STDERR_PREVIEW_BYTES: usize = 4096;

/// Bounded time spent draining stderr until EOF after a startup failure.
const STDERR_PREVIEW_LIMIT: Duration = Duration::from_millis(500);

/// Initial and maximum backoff intervals while polling startup state.
const INITIAL_POLL_DELAY: Duration = Duration::from_micros(200);
const MAX_POLL_DELAY: Duration = Duration::from_millis(5);

/// How long the guardian waits for `child-pid` or outer `bwrap` exit after the
/// runner closes the lifetime pipe before forcing outer `bwrap` to stop.
const GUARDIAN_SHUTDOWN_LIMIT_MS: i64 = 5_000;

/// How long the runner waits when reaping an already-stopped guardian process.
const GUARDIAN_REAP_LIMIT: Duration = Duration::from_secs(6);

/// Descriptor number for the read end of the gate pipe inside the sandbox.
/// Must stay below 10 because POSIX `sh` implementations such as `dash` reject
/// multi-digit redirection descriptors.
const GATE_FD: RawFd = 9;

/// POSIX `sh` gate run inside the sandbox before `exec`ing the target command.
/// Reads optional `env` name/value lines until `go`, closes descriptor 9,
/// removes its temporary variables, and replaces itself with `"$@"`.
/// `--` is omitted after `exec` because `dash` rejects `exec -- "$@"`.
const GATE_SCRIPT: &str = "\
_ts_k=''; \
while IFS= read -r _ts_k <&9; do \
if [ \"$_ts_k\" = go ]; then break; \
elif [ \"$_ts_k\" = env ]; then \
IFS= read -r _ts_n <&9 && IFS= read -r _ts_v <&9 || exit 97; \
export \"$_ts_n=$_ts_v\"; \
else exit 97; fi; \
done; \
_ts_rc=$?; \
exec 9<&-; \
[ \"$_ts_rc\" -eq 0 ] && [ \"$_ts_k\" = go ] || exit 97; \
unset _ts_k _ts_n _ts_v _ts_rc; \
exec \"$@\"";

/// Holds the descriptor number passed to Bubblewrap as `--info-fd`, kept at or
/// above `GATE_FD + 1` so it never collides with [`GATE_FD`]. While the runner
/// holds it, no `dup_above_gate` call or other file claims that number.
static INFO_NUM: LazyLock<io::Result<File>> = LazyLock::new(|| {
    let null = File::open("/dev/null")?;
    dup_above_gate(null.as_raw_fd()).map(File::from)
});

/// A spawned process whose exit status, termination, and stderr can be queried
/// while waiting for Bubblewrap to finish starting.
pub(super) trait StartedChild {
    fn exited(&mut self) -> io::Result<Option<ExitStatus>>;
    fn kill(&mut self);
    fn take_stderr_preview(&mut self) -> String;
}

impl StartedChild for Child {
    fn exited(&mut self) -> io::Result<Option<ExitStatus>> {
        self.try_wait()
    }

    fn kill(&mut self) {
        let _ = Child::kill(self);
        let _ = self.wait();
    }

    fn take_stderr_preview(&mut self) -> String {
        self.stderr
            .as_ref()
            .map(|stderr| read_fd_preview(stderr.as_raw_fd()))
            .unwrap_or_default()
    }
}

/// Which standard streams of the sandboxed command are piped to the runner.
#[derive(Debug, Clone, Copy)]
pub(super) struct StdioConfig {
    pub(super) stdin: bool,
    pub(super) stdout: bool,
    pub(super) stderr: bool,
}

impl StdioConfig {
    pub(super) const CAPTURED: Self = Self {
        stdin: false,
        stdout: true,
        stderr: true,
    };
}

/// Non-blocking pipe end registered with the Tokio reactor.
pub(super) struct AsyncPipe(AsyncFd<OwnedFd>);

impl AsyncPipe {
    fn new(fd: OwnedFd) -> io::Result<Self> {
        set_nonblocking(fd.as_raw_fd())?;
        // SAFETY: `fd` is uniquely owned here and stays open until `AsyncFd` drops.
        Ok(Self(unsafe { AsyncFd::register(fd)? }))
    }
}

impl AsyncRead for AsyncPipe {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            let mut guard = match self.0.poll_read_ready(cx) {
                Poll::Ready(Ok(guard)) => guard,
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Pending => return Poll::Pending,
            };
            let unfilled = buf.initialize_unfilled();
            // SAFETY: `unfilled` is valid writable memory of length `unfilled.len()`.
            let count = unsafe {
                libc::read(
                    self.0.get_ref().as_raw_fd(),
                    unfilled.as_mut_ptr().cast(),
                    unfilled.len(),
                )
            };
            if count >= 0 {
                let Ok(read) = usize::try_from(count) else {
                    return Poll::Ready(Err(io::Error::other("invalid read byte count")));
                };
                buf.advance(read);
                return Poll::Ready(Ok(()));
            }
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::WouldBlock {
                guard.clear_ready();
            } else if error.kind() != io::ErrorKind::Interrupted {
                return Poll::Ready(Err(error));
            }
        }
    }
}

impl AsyncWrite for AsyncPipe {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        loop {
            let mut guard = match self.0.poll_write_ready(cx) {
                Poll::Ready(Ok(guard)) => guard,
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Pending => return Poll::Pending,
            };
            // SAFETY: `buf` is valid readable memory of length `buf.len()`.
            let count = unsafe {
                libc::write(self.0.get_ref().as_raw_fd(), buf.as_ptr().cast(), buf.len())
            };
            if count >= 0 {
                let Ok(written) = usize::try_from(count) else {
                    return Poll::Ready(Err(io::Error::other("invalid write byte count")));
                };
                return Poll::Ready(Ok(written));
            }
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::WouldBlock {
                guard.clear_ready();
            } else if error.kind() != io::ErrorKind::Interrupted {
                return Poll::Ready(Err(error));
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// Synchronous handle to the guardian process supervising Bubblewrap.
pub(super) struct GuardedChild {
    pid: i32,
    reaper: Arc<Mutex<Option<i32>>>,
    stdin: Option<OwnedFd>,
    stdout: Option<OwnedFd>,
    stderr: Option<OwnedFd>,
    status: Option<ExitStatus>,
}

impl GuardedChild {
    fn poll_exit(&mut self) -> io::Result<Option<ExitStatus>> {
        if let Some(status) = self.status {
            return Ok(Some(status));
        }
        let mut slot = self.reaper.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(pid) = *slot else {
            return Ok(self.status);
        };
        let mut raw = 0;
        // SAFETY: `raw` points to valid writable storage.
        let waited = unsafe { libc::waitpid(pid, &mut raw, libc::WNOHANG) };
        if waited == pid {
            *slot = None;
            let status = ExitStatus::from_raw(raw);
            self.status = Some(status);
            Ok(Some(status))
        } else if waited == 0 {
            Ok(None)
        } else {
            Err(io::Error::last_os_error())
        }
    }

    fn wait_sync(&mut self) -> io::Result<ExitStatus> {
        if let Some(status) = self.status {
            return Ok(status);
        }
        let mut slot = self.reaper.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(pid) = slot.take() else {
            return Ok(self.status.unwrap_or_else(|| ExitStatus::from_raw(0)));
        };
        drop(slot);
        let status = waitpid_blocking(pid)?;
        self.status = Some(status);
        Ok(status)
    }

    /// Reads captured output and waits for the guardian and Bubblewrap to exit.
    pub(super) fn wait_with_output(mut self) -> io::Result<Output> {
        drop(self.stdin.take());
        let stdout = self.stdout.take().map(File::from);
        let stderr = self.stderr.take().map(File::from);
        let (out_res, err_res) = thread::scope(|scope| {
            let err_thread = scope.spawn(|| read_all(stderr));
            let out = read_all(stdout);
            let err = err_thread
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("stderr reader panicked")));
            (out, err)
        });
        let status = self.wait_sync()?;
        Ok(Output {
            status,
            stdout: out_res?,
            stderr: err_res?,
        })
    }

    /// Converts this synchronous handle into an async handle inside a Tokio runtime.
    pub(super) fn into_async(mut self) -> io::Result<AsyncGuardedChild> {
        let stdin = self.stdin.take().map(AsyncPipe::new).transpose()?;
        let stdout = self.stdout.take().map(AsyncPipe::new).transpose()?;
        let stderr = self.stderr.take().map(AsyncPipe::new).transpose()?;
        let pidfd = open_pidfd(self.pid)?;
        let pidfd = match pidfd {
            // SAFETY: `fd` is uniquely owned here and stays open until `AsyncFd` drops.
            Some(fd) => Some(unsafe { AsyncFd::register(fd)? }),
            None => None,
        };
        Ok(AsyncGuardedChild {
            reaper: Arc::clone(&self.reaper),
            pidfd,
            stdin,
            stdout,
            stderr,
            status: self.status,
        })
    }
}

impl StartedChild for GuardedChild {
    fn exited(&mut self) -> io::Result<Option<ExitStatus>> {
        self.poll_exit()
    }

    fn kill(&mut self) {
        let slot = self.reaper.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(pid) = *slot else {
            return;
        };
        drop(slot);
        // The caller already dropped the lifetime pipe so the guardian cleans up
        // inner and outer Bubblewrap itself; force-kill only if it stalls.
        if reap_pid_bounded(pid, GUARDIAN_REAP_LIMIT).is_none() {
            let _ = kill(Pid::from_raw(pid), Signal::SIGKILL);
            let _ = waitpid_blocking(pid);
        }
        let mut slot = self.reaper.lock().unwrap_or_else(PoisonError::into_inner);
        *slot = None;
    }

    fn take_stderr_preview(&mut self) -> String {
        self.stderr
            .as_ref()
            .map(|stderr| read_fd_preview(stderr.as_raw_fd()))
            .unwrap_or_default()
    }
}

/// Async handle to a guarded Bubblewrap process.
pub(super) struct AsyncGuardedChild {
    reaper: Arc<Mutex<Option<i32>>>,
    pidfd: Option<AsyncFd<OwnedFd>>,
    pub(super) stdin: Option<AsyncPipe>,
    pub(super) stdout: Option<AsyncPipe>,
    pub(super) stderr: Option<AsyncPipe>,
    status: Option<ExitStatus>,
}

impl AsyncGuardedChild {
    pub(super) async fn wait(&mut self) -> io::Result<ExitStatus> {
        if let Some(status) = self.status {
            return Ok(status);
        }
        if let Some(pidfd) = self.pidfd.take() {
            let _ = pidfd.readable().await?;
        }
        let pid = self
            .reaper
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(pid) = pid {
            let status = waitpid_blocking(pid)?;
            self.status = Some(status);
            Ok(status)
        } else {
            Ok(self.status.unwrap_or_else(|| ExitStatus::from_raw(0)))
        }
    }

    #[cfg(test)]
    pub(super) async fn wait_with_output(mut self) -> io::Result<Output> {
        use tokio::io::AsyncReadExt;

        drop(self.stdin.take());
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let out_pipe = self.stdout.take();
        let err_pipe = self.stderr.take();
        let read_out = async {
            if let Some(mut pipe) = out_pipe {
                pipe.read_to_end(&mut stdout).await?;
            }
            io::Result::Ok(())
        };
        let read_err = async {
            if let Some(mut pipe) = err_pipe {
                pipe.read_to_end(&mut stderr).await?;
            }
            io::Result::Ok(())
        };
        tokio::try_join!(read_out, read_err)?;
        let status = self.wait().await?;
        Ok(Output {
            status,
            stdout,
            stderr,
        })
    }
}

fn read_all(file: Option<File>) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    if let Some(mut file) = file {
        file.read_to_end(&mut bytes)?;
    }
    Ok(bytes)
}

fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: `fcntl(F_GETFL)` / `F_SETFL` operate only on an open descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: setting `O_NONBLOCK` preserves all existing file status flags.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn waitpid_blocking(pid: i32) -> io::Result<ExitStatus> {
    let mut raw = 0;
    loop {
        // SAFETY: `raw` points to valid writable storage.
        let waited = unsafe { libc::waitpid(pid, &mut raw, 0) };
        if waited == pid {
            return Ok(ExitStatus::from_raw(raw));
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

fn reap_pid_bounded(pid: i32, limit: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + limit;
    let mut delay = INITIAL_POLL_DELAY;
    loop {
        let mut raw = 0;
        // SAFETY: `raw` points to valid writable storage.
        let waited = unsafe { libc::waitpid(pid, &mut raw, libc::WNOHANG) };
        if waited == pid {
            return Some(ExitStatus::from_raw(raw));
        }
        if waited < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD) {
            return Some(ExitStatus::from_raw(0));
        }
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        thread::sleep(delay.min(deadline - now));
        delay = (delay * 2).min(MAX_POLL_DELAY);
    }
}

/// The descriptor number that Bubblewrap receives for `--info-fd`.
fn info_num() -> io::Result<RawFd> {
    INFO_NUM
        .as_ref()
        .map(AsRawFd::as_raw_fd)
        .map_err(|error| io::Error::other(format!("cannot reserve info-fd: {error}")))
}

/// Bubblewrap options required by [`start`].
pub(super) fn options() -> [String; 2] {
    let info = info_num().unwrap_or(-1);
    ["--info-fd".into(), info.to_string()]
}

/// Prefix inserted right after `--` so the gate runs inside the sandbox before
/// the target program and its arguments.
pub(super) fn gate_command() -> [&'static str; 4] {
    ["/bin/sh", "-c", GATE_SCRIPT, "sh"]
}

/// Checks that every secret variable can be framed unambiguously for [`GATE_SCRIPT`].
pub(super) fn validate_secrets(secrets: &[(&str, &str)]) -> io::Result<()> {
    for &(name, value) in secrets {
        let mut chars = name.chars();
        let valid_first = chars
            .next()
            .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_');
        let valid_rest = chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_');
        if !valid_first || !valid_rest {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid environment variable name for sandbox gate: {name:?}"),
            ));
        }
        if value.contains(['\n', '\0']) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("environment variable {name} cannot contain newlines or NUL bytes"),
            ));
        }
    }
    Ok(())
}

/// The first process of a sandbox. Dropping it empties the sandbox.
pub(super) struct FirstProcess {
    pidfd: OwnedFd,
    life: Option<OwnedFd>,
    guardian: Option<Arc<Mutex<Option<i32>>>>,
    ended: bool,
}

/// Starts a Bubblewrap command configured with [`options`] and [`gate_command`]
/// under an async-signal-safe guardian process that survives runner `SIGKILL`
/// long enough to avoid Bubblewrap's `eventfd` hang, then kills `child-pid` via
/// `pidfd_send_signal` and reaps outer Bubblewrap.
pub(super) fn start_guarded(
    command: Command,
    secrets: &[(&str, &str)],
    stdio: StdioConfig,
) -> io::Result<(GuardedChild, FirstProcess)> {
    validate_secrets(secrets)?;
    let info_num = info_num()?;
    let (info, info_writer) = create_info_memfd()?;
    let info_guardian = dup_above_gate(info.as_raw_fd())?;
    let (gate_raw, mut opener) = io::pipe()?;
    let gate = dup_above_gate(gate_raw.as_raw_fd())?;
    drop(gate_raw);
    let (life_raw, life_write) = io::pipe()?;
    let life_read = dup_above_gate(life_raw.as_raw_fd())?;
    drop(life_raw);
    let (ready_raw, mut ready_write) = io::pipe()?;
    let ready_read = dup_above_gate(ready_raw.as_raw_fd())?;
    drop(ready_raw);
    let (ack_read, ack_raw) = io::pipe()?;
    let ack_write = dup_above_gate(ack_raw.as_raw_fd())?;
    drop(ack_raw);

    let (stdin_parent, stdin_child) = make_stdio_pair(stdio.stdin, true)?;
    let (stdout_parent, stdout_child) = make_stdio_pair(stdio.stdout, false)?;
    let (stderr_parent, stderr_child) = make_stdio_pair(stdio.stderr, false)?;

    let exec_path = resolve_program(command.get_program())?;
    let mut argv = Vec::new();
    argv.push(c_string_from_os(command.get_program())?);
    for arg in command.get_args() {
        argv.push(c_string_from_os(arg)?);
    }
    let mut envp = Vec::new();
    for (key, value) in command.get_envs() {
        if let Some(value) = value {
            let mut entry = Vec::with_capacity(key.len() + value.len() + 1);
            entry.extend_from_slice(key.as_bytes());
            entry.push(b'=');
            entry.extend_from_slice(value.as_bytes());
            envp.push(CString::new(entry).map_err(|error| {
                io::Error::new(io::ErrorKind::InvalidInput, format!("invalid env: {error}"))
            })?);
        }
    }
    let cwd = command
        .get_current_dir()
        .map(|dir| c_string_from_os(dir.as_os_str()))
        .transpose()?;

    let mut argv_ptrs: Vec<*const libc::c_char> = argv.iter().map(|arg| arg.as_ptr()).collect();
    argv_ptrs.push(std::ptr::null());
    let mut envp_ptrs: Vec<*const libc::c_char> = envp.iter().map(|entry| entry.as_ptr()).collect();
    envp_ptrs.push(std::ptr::null());

    let fds = GuardianFds {
        info_read: info_guardian.as_raw_fd(),
        info_writer: info_writer.as_raw_fd(),
        info_num,
        gate: gate.as_raw_fd(),
        life_read: life_read.as_raw_fd(),
        ready_read: ready_read.as_raw_fd(),
        ack_write: ack_write.as_raw_fd(),
        stdin_child: stdin_child.as_raw_fd(),
        stdout_child: stdout_child.as_raw_fd(),
        stderr_child: stderr_child.as_raw_fd(),
    };
    let cwd_ptr = cwd.as_ref().map_or(std::ptr::null(), |dir| dir.as_ptr());

    // SAFETY: `fork()` is safe when the child executes only async-signal-safe
    // libc calls and exits with `_exit`, without touching Rust allocators,
    // locks, or destructors. All pointers stay alive in the parent across `fork()`
    // and are only read by the child before `execve()`.
    let guardian_pid = unsafe { libc::fork() };
    if guardian_pid < 0 {
        return Err(io::Error::last_os_error());
    }
    if guardian_pid == 0 {
        // Never returns.
        guardian_main(
            fds,
            exec_path.as_ptr(),
            argv_ptrs.as_ptr(),
            envp_ptrs.as_ptr(),
            cwd_ptr,
        );
    }

    drop((
        info_guardian,
        info_writer,
        gate,
        life_read,
        ready_read,
        ack_write,
        stdin_child,
        stdout_child,
        stderr_child,
    ));

    let reaper = Arc::new(Mutex::new(Some(guardian_pid)));
    let mut started = GuardedChild {
        pid: guardian_pid,
        reaper: Arc::clone(&reaper),
        stdin: stdin_parent,
        stdout: stdout_parent,
        stderr: stderr_parent,
        status: None,
    };
    let result = finish_start_with_handshake(
        &info,
        &mut started,
        &mut opener,
        secrets,
        INFO_LIMIT,
        READY_LIMIT,
        || {
            ready_write.write_all(b"!")?;
            wait_for_ack(ack_read.as_raw_fd(), READY_LIMIT)
        },
    );
    drop((ready_write, ack_read));
    match result {
        Ok(mut first) => {
            first.life = Some(life_write.into());
            first.guardian = Some(reaper);
            Ok((started, first))
        }
        Err(error) => {
            drop(opener);
            drop(life_write);
            started.kill();
            Err(error)
        }
    }
}

fn make_stdio_pair(piped: bool, is_stdin: bool) -> io::Result<(Option<OwnedFd>, OwnedFd)> {
    if piped {
        let (read_raw, write_raw) = io::pipe()?;
        let (parent, child_raw) = if is_stdin {
            (OwnedFd::from(write_raw), read_raw.as_raw_fd())
        } else {
            (OwnedFd::from(read_raw), write_raw.as_raw_fd())
        };
        let child = dup_above_gate(child_raw)?;
        Ok((Some(parent), child))
    } else {
        let null = File::open("/dev/null")
            .or_else(|_| File::options().read(true).write(true).open("/dev/null"))?;
        let child = dup_above_gate(null.as_raw_fd())?;
        Ok((None, child))
    }
}

fn c_string_from_os(value: &OsStr) -> io::Result<CString> {
    CString::new(value.as_bytes()).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("value contains NUL byte: {error}"),
        )
    })
}

fn resolve_program(program: &OsStr) -> io::Result<CString> {
    let path = Path::new(program);
    if program.as_bytes().contains(&b'/') {
        return c_string_from_os(program);
    }
    let Some(paths) = std::env::var_os("PATH") else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("PATH is unset while locating {}", path.display()),
        ));
    };
    for dir in std::env::split_paths(&paths) {
        let candidate: PathBuf = dir.join(path);
        if let Ok(meta) = fs::metadata(&candidate) {
            if meta.is_file() && meta.permissions().mode() & 0o111 != 0 {
                return c_string_from_os(candidate.as_os_str());
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("cannot find executable {} in PATH", path.display()),
    ))
}

#[derive(Clone, Copy)]
struct GuardianFds {
    info_read: RawFd,
    info_writer: RawFd,
    info_num: RawFd,
    gate: RawFd,
    life_read: RawFd,
    ready_read: RawFd,
    ack_write: RawFd,
    stdin_child: RawFd,
    stdout_child: RawFd,
    stderr_child: RawFd,
}

/// Runs in the forked guardian child using only async-signal-safe syscalls.
fn guardian_main(
    fds: GuardianFds,
    exec_path: *const libc::c_char,
    argv: *const *const libc::c_char,
    envp: *const *const libc::c_char,
    cwd: *const libc::c_char,
) -> ! {
    // SAFETY: all calls below are async-signal-safe POSIX/Linux syscalls.
    unsafe {
        let _ = libc::setpgid(0, 0);
        // Do not fork Bubblewrap if the runner already died during startup.
        if poll_fd_closed(fds.life_read, 0) {
            libc::_exit(0);
        }

        let mut mask = std::mem::zeroed::<libc::sigset_t>();
        let mut orig_mask = std::mem::zeroed::<libc::sigset_t>();
        libc::sigemptyset(&mut mask);
        libc::sigaddset(&mut mask, libc::SIGCHLD);
        if libc::sigprocmask(libc::SIG_BLOCK, &mask, &mut orig_mask) != 0 {
            libc::_exit(127);
        }
        let sigchld_fd = libc::signalfd(-1, &mask, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK);
        if sigchld_fd < 0 {
            libc::_exit(127);
        }

        let bwrap_pid = libc::fork();
        if bwrap_pid < 0 {
            libc::_exit(127);
        }
        if bwrap_pid == 0 {
            if libc::dup2(fds.stdin_child, libc::STDIN_FILENO) == -1
                || libc::dup2(fds.stdout_child, libc::STDOUT_FILENO) == -1
                || libc::dup2(fds.stderr_child, libc::STDERR_FILENO) == -1
                || libc::dup2(fds.info_writer, fds.info_num) == -1
                || libc::dup2(fds.gate, GATE_FD) == -1
            {
                libc::_exit(127);
            }
            libc::sigprocmask(libc::SIG_SETMASK, &orig_mask, std::ptr::null_mut());
            if !cwd.is_null() && libc::chdir(cwd) != 0 {
                libc::_exit(127);
            }
            libc::execve(exec_path, argv, envp);
            libc::_exit(127);
        }

        // Close every descriptor except the five the guardian needs. In
        // particular, `O_CLOEXEC` does not close on `fork()`, so the guardian
        // must drop its inherited copies of `life_write`, `opener`, and the
        // runner's stdio pipe ends immediately.
        close_all_except(&[
            fds.life_read,
            fds.info_read,
            sigchld_fd,
            fds.ready_read,
            fds.ack_write,
        ]);

        let mut inner_pidfd: RawFd = -1;
        let mut pollfds = [
            libc::pollfd {
                fd: fds.life_read,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: sigchld_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: fds.ready_read,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        loop {
            let ready = libc::poll(pollfds.as_mut_ptr(), 3, -1);
            if ready < 0 {
                continue;
            }
            if let Some(status) = try_reap(bwrap_pid) {
                // Outer Bubblewrap can exit while inner Bubblewrap (PID 1) is
                // still waiting for detached `setsid` descendants. Kill and
                // wait on `inner_pidfd` (captured before `send_gate`) so the
                // sandbox is empty and stdio pipes close immediately.
                if inner_pidfd >= 0 {
                    kill_and_wait_pidfd(inner_pidfd);
                }
                exit_like(status, &orig_mask);
            }
            if pollfds[2].fd >= 0
                && pollfds[2].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0
            {
                let mut byte = 0_u8;
                let n = libc::read(fds.ready_read, (&mut byte as *mut u8).cast(), 1);
                if n == 1 && byte == b'!' {
                    inner_pidfd = open_inner_pidfd(fds.info_read, bwrap_pid);
                    let reply = if inner_pidfd >= 0 { b'!' } else { b'?' };
                    let _ = libc::write(fds.ack_write, (&reply as *const u8).cast(), 1);
                }
                libc::close(fds.ready_read);
                libc::close(fds.ack_write);
                pollfds[2].fd = -1;
            }
            if pollfds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                let status =
                    shutdown_after_runner_exit(bwrap_pid, fds.info_read, sigchld_fd, inner_pidfd);
                exit_like(status, &orig_mask);
            }
            if pollfds[1].revents & libc::POLLIN != 0 {
                drain_signalfd(sigchld_fd);
            }
        }
    }
}

unsafe fn close_all_except(raw: &[RawFd]) {
    let mut keep = [0_i32; 8];
    let mut len = 0usize;
    for &fd in raw {
        if fd >= 0 && len < keep.len() {
            keep[len] = fd;
            len += 1;
        }
    }
    // Insertion sort avoids calling libc/allocators.
    let mut i = 1;
    while i < len {
        let val = keep[i];
        let mut j = i;
        while j > 0 && keep[j - 1] > val {
            keep[j] = keep[j - 1];
            j -= 1;
        }
        keep[j] = val;
        i += 1;
    }
    let mut next: u32 = 0;
    let mut k = 0;
    while k < len {
        if let Ok(fd) = u32::try_from(keep[k]) {
            if next < fd {
                let _ = libc::syscall(libc::SYS_close_range, next, fd - 1, 0_u32);
            }
            if fd >= next {
                next = fd.saturating_add(1);
            }
        }
        k += 1;
    }
    if next < u32::MAX {
        let _ = libc::syscall(libc::SYS_close_range, next, u32::MAX, 0_u32);
    }
}

unsafe fn poll_fd_closed(fd: RawFd, timeout_ms: libc::c_int) -> bool {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let ready = libc::poll(&mut pfd, 1, timeout_ms);
    ready > 0 && pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0
}

unsafe fn try_reap(pid: libc::pid_t) -> Option<libc::c_int> {
    let mut status = 0;
    let waited = libc::waitpid(pid, &mut status, libc::WNOHANG);
    if waited == pid {
        Some(status)
    } else {
        None
    }
}

unsafe fn drain_signalfd(fd: RawFd) {
    let mut buf = [0u8; 128];
    while libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) > 0 {}
}

unsafe fn monotonic_ms() -> i64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) != 0 {
        return 0;
    }
    ts.tv_sec
        .saturating_mul(1000)
        .saturating_add(ts.tv_nsec / 1_000_000)
}

unsafe fn open_inner_pidfd(info_read: RawFd, bwrap_pid: libc::pid_t) -> RawFd {
    let mut buf = [0u8; 4096];
    let count = libc::pread(info_read, buf.as_mut_ptr().cast(), buf.len(), 0);
    let Ok(len) = usize::try_from(count) else {
        return -1;
    };
    let Some(child_pid) = parse_child_pid_bytes(&buf[..len]) else {
        return -1;
    };
    if !proc_ppid_matches(child_pid, bwrap_pid) {
        return -1;
    }
    let pidfd = libc::syscall(libc::SYS_pidfd_open, child_pid, 0);
    let Ok(pidfd) = RawFd::try_from(pidfd) else {
        return -1;
    };
    if pidfd < 0 {
        return -1;
    }
    if !proc_ppid_matches(child_pid, bwrap_pid) {
        libc::close(pidfd);
        return -1;
    }
    pidfd
}

unsafe fn kill_and_wait_pidfd(pidfd: RawFd) {
    let no_details = std::ptr::null::<libc::siginfo_t>();
    let _ = libc::syscall(
        libc::SYS_pidfd_send_signal,
        pidfd,
        libc::SIGKILL,
        no_details,
        0,
    );
    let deadline = monotonic_ms().saturating_add(GUARDIAN_SHUTDOWN_LIMIT_MS);
    loop {
        let remaining = deadline - monotonic_ms();
        if remaining <= 0 {
            break;
        }
        let mut pfd = libc::pollfd {
            fd: pidfd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = libc::poll(&mut pfd, 1, remaining.min(100) as libc::c_int);
        if ready > 0 && pfd.revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP) != 0 {
            break;
        }
    }
    libc::close(pidfd);
}

unsafe fn shutdown_after_runner_exit(
    bwrap_pid: libc::pid_t,
    info_read: RawFd,
    sigchld_fd: RawFd,
    inner_pidfd: RawFd,
) -> libc::c_int {
    let deadline = monotonic_ms().saturating_add(GUARDIAN_SHUTDOWN_LIMIT_MS);
    let mut killed_inner = inner_pidfd >= 0;
    if killed_inner {
        kill_and_wait_pidfd(inner_pidfd);
    }
    loop {
        if let Some(status) = try_reap(bwrap_pid) {
            return status;
        }
        if !killed_inner {
            let pidfd = open_inner_pidfd(info_read, bwrap_pid);
            if pidfd >= 0 {
                kill_and_wait_pidfd(pidfd);
                killed_inner = true;
            }
        }
        let now = monotonic_ms();
        if now >= deadline {
            libc::kill(bwrap_pid, libc::SIGKILL);
            let mut status = 0;
            while libc::waitpid(bwrap_pid, &mut status, 0) < 0 {
                if *libc::__errno_location() != libc::EINTR {
                    break;
                }
            }
            return status;
        }
        let wait_ms = if killed_inner {
            (deadline - now).min(50) as libc::c_int
        } else {
            1
        };
        let mut pfd = libc::pollfd {
            fd: sigchld_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let _ = libc::poll(&mut pfd, 1, wait_ms);
        drain_signalfd(sigchld_fd);
    }
}

unsafe fn proc_ppid_matches(pid: i32, expected_ppid: libc::pid_t) -> bool {
    let mut path = [0u8; 32];
    let Some(path) = format_proc_status(pid, &mut path) else {
        return false;
    };
    let fd = libc::open(path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC);
    if fd < 0 {
        return false;
    }
    let mut buf = [0u8; 4096];
    let count = libc::read(fd, buf.as_mut_ptr().cast(), buf.len());
    libc::close(fd);
    let Ok(len) = usize::try_from(count) else {
        return false;
    };
    parse_ppid_bytes(&buf[..len]) == Some(expected_ppid)
}

fn format_proc_status(pid: i32, buf: &mut [u8; 32]) -> Option<&CStr> {
    if pid <= 0 {
        return None;
    }
    let prefix = b"/proc/";
    let suffix = b"/status\0";
    let mut digits = [0u8; 16];
    let mut n = pid;
    let mut d = 0usize;
    while n > 0 {
        digits[d] = b'0' + (n % 10) as u8;
        n /= 10;
        d += 1;
    }
    let total = prefix.len() + d + suffix.len();
    if total > buf.len() {
        return None;
    }
    let mut pos = 0;
    buf[pos..pos + prefix.len()].copy_from_slice(prefix);
    pos += prefix.len();
    for i in (0..d).rev() {
        buf[pos] = digits[i];
        pos += 1;
    }
    buf[pos..pos + suffix.len()].copy_from_slice(suffix);
    CStr::from_bytes_with_nul(&buf[..total]).ok()
}

fn parse_ppid_bytes(bytes: &[u8]) -> Option<libc::pid_t> {
    let needle = b"PPid:\t";
    let mut i = 0;
    while i + needle.len() <= bytes.len() {
        let at_line_start = i == 0 || bytes[i - 1] == b'\n';
        if at_line_start && &bytes[i..i + needle.len()] == needle {
            let mut j = i + needle.len();
            let mut value = 0i32;
            let mut saw_digit = false;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                saw_digit = true;
                value = value
                    .checked_mul(10)?
                    .checked_add(i32::from(bytes[j] - b'0'))?;
                j += 1;
            }
            return if saw_digit { Some(value) } else { None };
        }
        i += 1;
    }
    None
}

fn parse_child_pid_bytes(bytes: &[u8]) -> Option<i32> {
    let needle = b"\"child-pid\"";
    let mut i = 0;
    while i + needle.len() <= bytes.len() {
        if &bytes[i..i + needle.len()] == needle {
            let mut j = i + needle.len();
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j >= bytes.len() || bytes[j] != b':' {
                i += 1;
                continue;
            }
            j += 1;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            let mut value = 0i32;
            let mut saw_digit = false;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                saw_digit = true;
                value = value
                    .checked_mul(10)?
                    .checked_add(i32::from(bytes[j] - b'0'))?;
                j += 1;
            }
            let delimited = j < bytes.len()
                && (bytes[j].is_ascii_whitespace() || bytes[j] == b',' || bytes[j] == b'}');
            if saw_digit && delimited && value > 0 {
                return Some(value);
            }
            return None;
        }
        i += 1;
    }
    None
}

unsafe fn exit_like(status: libc::c_int, orig_mask: *const libc::sigset_t) -> ! {
    if libc::WIFEXITED(status) {
        libc::_exit(libc::WEXITSTATUS(status));
    }
    if libc::WIFSIGNALED(status) {
        let sig = libc::WTERMSIG(status);
        let mut action = std::mem::zeroed::<libc::sigaction>();
        action.sa_sigaction = libc::SIG_DFL;
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(sig, &action, std::ptr::null_mut());
        libc::sigprocmask(libc::SIG_SETMASK, orig_mask, std::ptr::null_mut());
        libc::kill(libc::getpid(), sig);
        libc::_exit(128 + sig);
    }
    libc::_exit(1);
}

#[cfg(test)]
fn start_with_limits<T: StartedChild>(
    mut command: Command,
    secrets: &[(&str, &str)],
    info_limit: Duration,
    ready_limit: Duration,
    spawn: impl FnOnce(Command) -> io::Result<T>,
) -> io::Result<(T, FirstProcess)> {
    validate_secrets(secrets)?;
    let info_num = info_num()?;
    let (info, info_writer) = create_info_memfd()?;
    let (gate_raw, mut opener) = io::pipe()?;
    let gate = dup_above_gate(gate_raw.as_raw_fd())?;
    drop(gate_raw);

    let info_fd = info_writer.as_raw_fd();
    let gate_fd = gate.as_raw_fd();
    // SAFETY: between fork and exec, the closure calls only `dup2`, which is
    // async-signal-safe, and does not allocate or lock. Both source descriptors
    // are strictly above `GATE_FD` and distinct from `info_num`.
    unsafe {
        command.pre_exec(move || {
            let _keep = (&info_writer, &gate);
            if libc::dup2(info_fd, info_num) == -1 || libc::dup2(gate_fd, GATE_FD) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }

    // Dropping `command` closes the runner's copies of `info_writer` and `gate`.
    let mut started = spawn(command)?;
    let result = finish_start(
        &info,
        &mut started,
        &mut opener,
        secrets,
        info_limit,
        ready_limit,
    );
    match result {
        Ok(first) => Ok((started, first)),
        Err(error) => {
            drop(opener);
            started.kill();
            Err(error)
        }
    }
}

#[cfg(test)]
fn finish_start(
    info: &File,
    started: &mut impl StartedChild,
    opener: &mut impl Write,
    secrets: &[(&str, &str)],
    info_limit: Duration,
    ready_limit: Duration,
) -> io::Result<FirstProcess> {
    finish_start_with_handshake(
        info,
        started,
        opener,
        secrets,
        info_limit,
        ready_limit,
        || Ok(()),
    )
}

fn finish_start_with_handshake(
    info: &File,
    started: &mut impl StartedChild,
    opener: &mut impl Write,
    secrets: &[(&str, &str)],
    info_limit: Duration,
    ready_limit: Duration,
    handshake: impl FnOnce() -> io::Result<()>,
) -> io::Result<FirstProcess> {
    let pid = wait_for_info(info, started, info_limit)?;
    let Some(first) = FirstProcess::open(pid)? else {
        return Err(exited_early_error(
            started,
            "Bubblewrap's first process exited before the sandbox started",
        ));
    };
    // Complete guardian pidfd acquisition before `send_gate` so Bubblewrap
    // cannot exit and leave a reparented `inner bwrap` behind.
    if let Err(error) = handshake() {
        if error.kind() == io::ErrorKind::TimedOut {
            return Err(error);
        }
        return Err(exited_early_error(started, &error.to_string()));
    }
    if let Err(error) = wait_until_ready(pid, ready_limit) {
        if error.kind() == io::ErrorKind::TimedOut {
            return Err(error);
        }
        return Err(exited_early_error(started, &error.to_string()));
    }
    send_gate(opener, secrets).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("failed to open sandbox gate: {error}"),
        )
    })?;
    Ok(first)
}

fn wait_for_ack(fd: RawFd, limit: Duration) -> io::Result<()> {
    let deadline = Instant::now() + limit;
    loop {
        let now = Instant::now();
        if now >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out waiting for sandbox guardian to attach to Bubblewrap",
            ));
        }
        let wait_ms = (deadline - now).as_millis().clamp(1, i32::MAX as u128) as libc::c_int;
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` points to one valid entry for the duration of the call.
        let ready = unsafe { libc::poll(&mut pfd, 1, wait_ms) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if ready == 0 {
            continue;
        }
        let mut reply = 0_u8;
        // SAFETY: `reply` points to 1 valid writable byte.
        let count = unsafe { libc::read(fd, (&mut reply as *mut u8).cast(), 1) };
        if count < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if count == 1 && reply == b'!' {
            return Ok(());
        }
        return Err(io::Error::other(
            "Bubblewrap's first process exited before the guardian attached",
        ));
    }
}

fn dup_above_gate(fd: RawFd) -> io::Result<OwnedFd> {
    let min_fd = GATE_FD + 1;
    // SAFETY: `fcntl(F_DUPFD_CLOEXEC)` only duplicates an open descriptor.
    let dup = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, min_fd) };
    if dup < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fcntl` just returned a new owned file descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(dup) })
}

fn create_info_memfd() -> io::Result<(File, OwnedFd)> {
    // SAFETY: `c"tokensave-bwrap-info"` is a valid NUL-terminated string.
    let fd = unsafe { libc::memfd_create(c"tokensave-bwrap-info".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `memfd_create` just returned a new owned file descriptor.
    let info = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    let writer = dup_above_gate(info.as_raw_fd())?;
    Ok((info, writer))
}

fn read_info(info: &File) -> io::Result<String> {
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut offset = 0u64;
    loop {
        let read = info.read_at(&mut chunk, offset)?;
        if read == 0 {
            break;
        }
        offset += read as u64;
        if offset > MAX_INFO_BYTES {
            return Err(io::Error::other(
                "Bubblewrap wrote more than the maximum startup report size",
            ));
        }
        bytes.extend_from_slice(&chunk[..read]);
    }
    String::from_utf8(bytes).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Bubblewrap wrote invalid UTF-8 to info-fd: {error}"),
        )
    })
}

fn parse_child_pid(info: &Value) -> io::Result<i32> {
    info["child-pid"]
        .as_i64()
        .and_then(|pid| i32::try_from(pid).ok())
        .filter(|pid| *pid > 0)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "Bubblewrap did not name the first process",
            )
        })
}

fn exited_early_error(started: &mut impl StartedChild, message: &str) -> io::Error {
    let detail = started.take_stderr_preview();
    if detail.is_empty() {
        io::Error::other(message)
    } else {
        io::Error::other(format!("{message}: {detail}"))
    }
}

fn startup_failure(started: &mut impl StartedChild, status: ExitStatus) -> io::Error {
    exited_early_error(
        started,
        &format!("Bubblewrap failed before starting the sandbox ({status})"),
    )
}

fn wait_for_info(info: &File, started: &mut impl StartedChild, limit: Duration) -> io::Result<i32> {
    let deadline = Instant::now() + limit;
    let mut poll_delay = INITIAL_POLL_DELAY;
    loop {
        let text = read_info(info)?;
        if !text.is_empty() {
            if let Ok(value) = serde_json::from_str::<Value>(&text) {
                return parse_child_pid(&value);
            }
        }
        if let Some(status) = started.exited()? {
            // Re-read once in case Bubblewrap wrote the report just before exiting.
            let final_text = read_info(info)?;
            if !final_text.is_empty() {
                let value: Value = serde_json::from_str(&final_text)?;
                return parse_child_pid(&value);
            }
            return Err(startup_failure(started, status));
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                if text.is_empty() {
                    "timed out waiting for Bubblewrap to report the first process"
                } else {
                    "timed out waiting for Bubblewrap to finish its startup report"
                },
            ));
        }
        thread::sleep(poll_delay.min(deadline - now));
        poll_delay = (poll_delay * 2).min(MAX_POLL_DELAY);
    }
}

/// Waits until Bubblewrap's first process has finished setup and forked the
/// gate shell (runner death is supervised by the guardian process instead of
/// `--die-with-parent`). Opening the gate earlier could race with sandbox
/// setup or let the program start before the gate shell is running.
fn wait_until_ready(pid: i32, limit: Duration) -> io::Result<()> {
    let deadline = Instant::now() + limit;
    let children_path = format!("/proc/{pid}/task/{pid}/children");
    let status_path = format!("/proc/{pid}/status");
    let mut poll_delay = INITIAL_POLL_DELAY;
    loop {
        let children = fs::read_to_string(&children_path).unwrap_or_default();
        if !children.trim().is_empty() {
            return Ok(());
        }
        let Ok(status) = fs::read_to_string(&status_path) else {
            return Err(io::Error::other(
                "Bubblewrap's first process exited before the sandbox became ready",
            ));
        };
        if status.lines().any(|line| line.starts_with("State:\tZ")) {
            return Err(io::Error::other(
                "Bubblewrap's first process exited before the sandbox became ready",
            ));
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out waiting for Bubblewrap to start the sandbox gate",
            ));
        }
        thread::sleep(poll_delay.min(deadline - now));
        poll_delay = (poll_delay * 2).min(MAX_POLL_DELAY);
    }
}

fn send_gate(opener: &mut impl Write, secrets: &[(&str, &str)]) -> io::Result<()> {
    let mut payload = Vec::new();
    for &(name, value) in secrets {
        payload.extend_from_slice(b"env\n");
        payload.extend_from_slice(name.as_bytes());
        payload.push(b'\n');
        payload.extend_from_slice(value.as_bytes());
        payload.push(b'\n');
    }
    payload.extend_from_slice(b"go\n");
    let result = opener.write_all(&payload);
    payload.fill(0);
    result
}

fn read_fd_preview(fd: RawFd) -> String {
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 1024];
    let deadline = Instant::now() + STDERR_PREVIEW_LIMIT;
    while bytes.len() < STDERR_PREVIEW_BYTES {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let wait_ms = (deadline - now).as_millis().clamp(1, i32::MAX as u128) as libc::c_int;
        let mut pollfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pollfd` points to one valid entry for the duration of the call.
        let ready = unsafe { libc::poll(&mut pollfd, 1, wait_ms) };
        if ready < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if ready == 0 {
            break;
        }
        if pollfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) == 0 {
            break;
        }
        let remaining = (STDERR_PREVIEW_BYTES - bytes.len()).min(chunk.len());
        // SAFETY: `chunk` is valid for writes up to `remaining` bytes.
        let count = unsafe { libc::read(fd, chunk.as_mut_ptr().cast(), remaining) };
        if count < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if count == 0 {
            break;
        }
        let Ok(read) = usize::try_from(count) else {
            break;
        };
        bytes.extend_from_slice(&chunk[..read]);
    }
    String::from_utf8_lossy(&bytes).trim().to_owned()
}

fn open_pidfd(pid: i32) -> io::Result<Option<OwnedFd>> {
    // SAFETY: the call takes only numbers and returns a new file or an error.
    let file = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if let Some(file) = RawFd::try_from(file).ok().filter(|file| *file >= 0) {
        // SAFETY: the kernel has just opened this file for this caller alone.
        return Ok(Some(unsafe { OwnedFd::from_raw_fd(file) }));
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        return Ok(None);
    }
    Err(error)
}

impl FirstProcess {
    /// Takes hold of a process that waits for the runner. `None` if it has
    /// already ended.
    pub(super) fn open(pid: i32) -> io::Result<Option<Self>> {
        match open_pidfd(pid) {
            Ok(Some(pidfd)) => Ok(Some(Self {
                pidfd,
                life: None,
                guardian: None,
                ended: false,
            })),
            Ok(None) => Ok(None),
            Err(error) => {
                // Avoid leaving a process stuck behind an open gate.
                let _ = kill(Pid::from_raw(pid), Signal::SIGKILL);
                Err(error)
            }
        }
    }

    /// Kills the sandbox and waits until it is empty, which usually takes a few
    /// milliseconds. Consumes `self` so [`Drop`] does not repeat the wait.
    pub(super) fn end(mut self) -> io::Result<()> {
        self.ended = true;
        self.kill_and_wait()
    }

    fn kill_and_wait(&self) -> io::Result<()> {
        let file = self.pidfd.as_raw_fd();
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
        if !self.ended {
            self.ended = true;
            if let Err(error) = self.kill_and_wait() {
                eprintln!("cannot stop a sandbox: {error}");
            }
        }
        drop(self.life.take());
        if let Some(guardian) = self.guardian.take() {
            let pid = guardian
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            if let Some(pid) = pid {
                if reap_pid_bounded(pid, GUARDIAN_REAP_LIMIT).is_none() {
                    let _ = kill(Pid::from_raw(pid), Signal::SIGKILL);
                    let _ = waitpid_blocking(pid);
                }
            }
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::path::Path;
    use std::process::Stdio;

    use super::*;

    fn sh(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", script, "sh"])
            .args(options())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        command
    }

    fn is_gone_or_zombie(pid: u32) -> bool {
        let Ok(status) = fs::read_to_string(format!("/proc/{pid}/status")) else {
            return true;
        };
        status.lines().any(|line| line.starts_with("State:\tZ"))
    }

    #[test]
    fn stalled_info_fd_times_out_and_kills_child() {
        let started_at = Instant::now();
        let pid_file = tempfile::NamedTempFile::new().unwrap();
        let script = format!("echo $$ > {}; sleep 30", pid_file.path().display());
        let result = start_with_limits(
            sh(&script),
            &[],
            Duration::from_millis(150),
            READY_LIMIT,
            |mut command| command.spawn(),
        );
        let error = result.err().expect("stalled info-fd must fail");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(
            started_at.elapsed() < Duration::from_secs(5),
            "startup timed out too slowly: {:?}",
            started_at.elapsed()
        );
        if let Ok(text) = fs::read_to_string(pid_file.path()) {
            if let Ok(pid) = text.trim().parse::<u32>() {
                assert!(is_gone_or_zombie(pid), "stalled child {pid} survived");
            }
        }
    }

    #[test]
    fn truncated_info_fd_times_out_and_kills_child() {
        let script = "printf '{\"child-pid\":' > /proc/self/fd/\"$2\"; sleep 30";
        let result = start_with_limits(
            sh(script),
            &[],
            Duration::from_millis(150),
            READY_LIMIT,
            |mut command| command.spawn(),
        );
        let error = result.err().expect("truncated info-fd must fail");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(
            error.to_string().contains("finish its startup report"),
            "unexpected message: {error}"
        );
    }

    #[test]
    fn empty_info_fd_on_exit_returns_startup_error_with_stderr() {
        let script = "echo 'uid map denied' >&2; exit 1";
        let result = start_with_limits(
            sh(script),
            &[],
            Duration::from_secs(2),
            READY_LIMIT,
            |mut command| command.spawn(),
        );
        let error = result.err().expect("empty info-fd must fail");
        let message = error.to_string();
        assert!(
            message.contains("failed before starting the sandbox"),
            "unexpected message: {message}"
        );
        assert!(
            message.contains("uid map denied"),
            "stderr missing from message: {message}"
        );
    }

    #[test]
    fn invalid_or_missing_child_pid_fails_and_kills_child() {
        for json in ["not-json", "{}", "{\"child-pid\":0}", "{\"child-pid\":-5}"] {
            let script = format!("printf '%s' '{json}' > /proc/self/fd/\"$2\"; sleep 30");
            let result = start_with_limits(
                sh(&script),
                &[],
                Duration::from_secs(2),
                READY_LIMIT,
                |mut command| command.spawn(),
            );
            assert!(result.is_err(), "expected error for info payload {json}");
        }
    }

    #[test]
    fn exited_first_process_returns_error() {
        let mut short_lived = Command::new("true").spawn().unwrap();
        let dead_pid = short_lived.id();
        let _ = short_lived.wait().unwrap();
        let script =
            format!("printf '{{\"child-pid\":{dead_pid}}}' > /proc/self/fd/\"$2\"; sleep 30");
        let result = start_with_limits(
            sh(&script),
            &[],
            Duration::from_secs(2),
            READY_LIMIT,
            |mut command| command.spawn(),
        );
        let error = result.err().expect("missing first process must fail");
        assert!(
            error
                .to_string()
                .contains("exited before the sandbox started"),
            "unexpected message: {error}"
        );
        assert!(!Path::new(&format!("/proc/{dead_pid}")).exists());
    }

    #[test]
    fn validate_secrets_rejects_invalid_names_and_values() {
        assert!(validate_secrets(&[("ANTHROPIC_API_KEY", "sk-123 $HOME \"q\" 's'")]).is_ok());
        assert!(validate_secrets(&[("", "v")]).is_err());
        assert!(validate_secrets(&[("1BAD", "v")]).is_err());
        assert!(validate_secrets(&[("BAD-NAME", "v")]).is_err());
        assert!(validate_secrets(&[("GOOD", "line1\nline2")]).is_err());
        assert!(validate_secrets(&[("GOOD", "has\0nul")]).is_err());
    }

    #[test]
    fn guardian_parsers_handle_valid_partial_and_malformed_inputs() {
        assert_eq!(
            parse_child_pid_bytes(b"{\"child-pid\": 1234}\n"),
            Some(1234)
        );
        assert_eq!(
            parse_child_pid_bytes(b"{\"child-pid\":42,\"x\":1}"),
            Some(42)
        );
        assert_eq!(parse_child_pid_bytes(b"{\"child-pid\": 12"), None);
        assert_eq!(parse_child_pid_bytes(b"{\"child-pid\": 0}"), None);
        assert_eq!(parse_child_pid_bytes(b"{\"child-pid\": -3}"), None);
        assert_eq!(parse_child_pid_bytes(b"{}"), None);
        assert_eq!(parse_ppid_bytes(b"Name:\tbwrap\nPPid:\t9876\n"), Some(9876));
        assert_eq!(parse_ppid_bytes(b"XPPid:\t111\nPPid:\t222\n"), Some(222));
        let mut buf = [0u8; 32];
        assert_eq!(
            format_proc_status(12345, &mut buf).and_then(|s| s.to_str().ok()),
            Some("/proc/12345/status")
        );
    }

    #[test]
    fn wait_until_ready_fails_when_process_exits_early() {
        let mut short_lived = Command::new("true").spawn().unwrap();
        let dead_pid = short_lived.id() as i32;
        let _ = short_lived.wait().unwrap();
        let error = wait_until_ready(dead_pid, Duration::from_secs(1)).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("exited before the sandbox became ready"),
            "unexpected message: {error}"
        );
    }

    #[test]
    fn handshake_failure_attaches_delayed_and_chunked_stderr() {
        let (info, info_writer) = create_info_memfd().unwrap();
        let (ack_read, mut ack_write) = io::pipe().unwrap();
        ack_write.write_all(b"?").unwrap();
        drop(ack_write);

        let mut child = Command::new("/bin/sh")
            .args([
                "-c",
                "sleep 0.04; printf 'bwrap: ' >&2; sleep 0.02; \
                 printf \"Can't find source path\\n\" >&2; exit 1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        File::from(info_writer)
            .write_all(format!("{{\"child-pid\":{}}}", child.id()).as_bytes())
            .unwrap();

        let mut opener = io::sink();
        let error = finish_start_with_handshake(
            &info,
            &mut child,
            &mut opener,
            &[],
            Duration::from_secs(2),
            READY_LIMIT,
            || wait_for_ack(ack_read.as_raw_fd(), READY_LIMIT),
        )
        .err()
        .expect("b'?' ack must return Err");
        let _ = child.wait();
        let message = error.to_string();
        assert!(
            message.contains("exited before the guardian attached"),
            "unexpected message: {message}"
        );
        assert!(
            message.contains("bwrap: Can't find source path"),
            "stderr missing or truncated: {message}"
        );
    }
}
