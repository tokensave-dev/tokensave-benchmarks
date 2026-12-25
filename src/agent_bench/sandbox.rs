//! Keeps agent sessions and graded code inside their own trial.
//!
//! Claude Code confines its file tools to the checkout, but the TokenSave
//! server that it starts can open any project on the machine, and a grader
//! runs code that the agent wrote. Both get the same two layers, which need no
//! privileges:
//!
//! - **Bubblewrap** starts them with their own file system, processes and IPC.
//!   They see the system, the programs they need and their own trial, and can
//!   write only their own trial. Everything they start ends with them. A grader
//!   also has no network, and a session does, because it needs the model.
//! - **Landlock** refuses signals to processes and connections to abstract
//!   Unix sockets outside. A session shares the latter with the system through
//!   the network.
//!
//! Nothing that the runner inherited goes with them: no open file except
//! standard input, output and error, and no key of the operator.

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use tempfile::TempDir;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Child;
use tokio::runtime::Handle;
use tokio::time;

#[cfg(target_os = "linux")]
use super::first_process;
use super::{isolated, pinned, PilotResult};
use crate::isolation::IsolatedEnv;
use crate::process::{self, ProcessGroup};

/// How long one self-check may take.
const CHECK_LIMIT: Duration = Duration::from_secs(60);

/// Most bytes that a command may write to standard output, and to standard error.
const MAX_OUTPUT_BYTES: u64 = 64 << 20;

const BUBBLEWRAP: &str = "bwrap";

/// Directories that programs need and that hold no evaluation material.
const SYSTEM: [&str; 8] = [
    "/usr", "/bin", "/sbin", "/lib", "/lib32", "/lib64", "/etc", "/sys",
];

/// What stops a process from leaving its trial.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Confinement {
    /// Bubblewrap and Landlock.
    Bubblewrap,
    /// Nothing. Only for systems without them, and never the default.
    Off,
}

impl Confinement {
    /// Fails if the system cannot confine a process, unless the operator
    /// accepted that.
    pub(super) fn select(allow_unsandboxed: bool) -> PilotResult<Self> {
        if allow_unsandboxed {
            return Ok(Self::Off);
        }
        Self::Bubblewrap.check().map_err(|error| {
            format!(
                "cannot confine agents to their trial: {error}. --allow-unsandboxed runs \
                 without it, and the records say so"
            )
        })?;
        Ok(Self::Bubblewrap)
    }

    /// Starts a program with both layers.
    fn check(self) -> PilotResult<()> {
        on_restricted_thread(|| Ok(()))?;
        let env = IsolatedEnv::new("balanced")?;
        let cwd = TempDir::with_prefix("tokensave-agent-check-")?;
        let sandbox = Sandbox::new(self, &env, cwd.path());
        let output = sandbox
            .output_now(sandbox.command("true", &env, cwd.path()))
            .map_err(|error| format!("Bubblewrap ({BUBBLEWRAP}) does not start: {error}"))?;
        if !output.status.success() {
            return Err(format!(
                "Bubblewrap cannot create a sandbox, which needs unprivileged user namespaces: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )
            .into());
        }
        Ok(())
    }

    /// The strongest confinement that the tests can expect on this system.
    #[cfg(test)]
    pub(super) fn for_tests() -> Self {
        if cfg!(target_os = "linux") {
            Self::Bubblewrap
        } else {
            Self::Off
        }
    }

    /// The name in the manifest.
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Bubblewrap => "bubblewrap",
            Self::Off => "none",
        }
    }
}

/// The paths that one process and its children may use.
#[derive(Debug, Clone)]
pub(super) struct Sandbox {
    confinement: Confinement,
    network: bool,
    readable: Vec<PathBuf>,
    writable: Vec<PathBuf>,
}

impl Sandbox {
    /// Allows the system, and both directories of a trial with full access.
    pub(super) fn new(confinement: Confinement, env: &IsolatedEnv, cwd: &Path) -> Self {
        Self {
            confinement,
            network: false,
            readable: SYSTEM.iter().map(PathBuf::from).collect(),
            writable: vec![env.root().to_owned(), cwd.to_owned()],
        }
    }

    /// Allows connections, also to services on this machine.
    pub(super) fn network(mut self) -> Self {
        self.network = true;
        // Often a link into `/run`, which is not allowed as a whole.
        self.readable
            .extend(Path::new("/etc/resolv.conf").canonicalize());
        self
    }

    pub(super) fn read(mut self, path: impl Into<PathBuf>) -> Self {
        self.readable.push(path.into());
        self
    }

    pub(super) fn write(mut self, path: impl Into<PathBuf>) -> Self {
        self.writable.push(path.into());
        self
    }

    /// Allows the installed Rust toolchains and the downloaded crates.
    pub(super) fn rust_toolchain(mut self) -> Self {
        let home = std::env::home_dir();
        let directory = |variable: &str, default: &str| {
            std::env::var_os(variable)
                .map(PathBuf::from)
                .or_else(|| home.as_ref().map(|home| home.join(default)))
        };
        self.readable.extend(directory("RUSTUP_HOME", ".rustup"));
        match directory("CARGO_HOME", ".cargo") {
            Some(cargo) => self.cargo_home(&cargo),
            None => self,
        }
    }

    /// Allows the parts of Cargo's directory that hold programs and crates. The
    /// rest, also the configuration, can hold registry credentials.
    pub(super) fn cargo_home(mut self, cargo: &Path) -> Self {
        let needed = ["bin", "registry", "git"];
        self.readable
            .extend(needed.iter().map(|name| cargo.join(name)));
        self
    }

    /// A command that can use only the allowed paths and its own program.
    /// Arguments and variables that are added to it go to the program. Its output
    /// is discarded unless the caller asks for it.
    pub(super) fn command(
        &self,
        program: impl AsRef<OsStr>,
        env: &IsolatedEnv,
        cwd: &Path,
    ) -> Command {
        let program = program.as_ref();
        if self.confinement == Confinement::Off {
            return isolated(program, env, cwd);
        }
        let mut command = isolated(BUBBLEWRAP, env, cwd);
        // Its own user, process, IPC, network and host name spaces. It ends with
        // the runner, and cannot type into the operator's terminal.
        command
            .args(["--unshare-all", "--die-with-parent", "--new-session"])
            .args(first_process::options())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if self.network {
            command.arg("--share-net");
        }
        command.args(["--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp"]);
        let mut bind = |option: &str, path: &Path| {
            if path.exists() {
                command.arg(option).args([path, path]);
            }
        };
        for path in &self.readable {
            bind("--ro-bind", path);
        }
        bind("--ro-bind", &pinned(Path::new(program)));
        for path in &self.writable {
            bind("--bind", path);
        }
        command.arg("--chdir").arg(cwd).arg("--").arg(program);
        command
    }

    /// Starts a command from [`Self::command`].
    pub(super) fn spawn(&self, command: Command) -> io::Result<(Child, Running)> {
        if self.confinement == Confinement::Off {
            let (child, group) = process::spawn(command).map_err(io::Error::other)?;
            let running = Running {
                first: None,
                group,
                _thread: None,
            };
            return Ok((child, running));
        }
        if command.get_program() != BUBBLEWRAP {
            return Err(io::Error::other("the command is not from this sandbox"));
        }
        // The thread lives as long as the command, because `--die-with-parent`
        // refers to the thread.
        let runtime = Handle::current();
        let (started, result) = mpsc::channel();
        let (keep, end) = mpsc::channel::<()>();
        thread::spawn(move || {
            let child = restrict_thread().and_then(|()| {
                let _guard = runtime.enter();
                first_process::start(command, |command| {
                    process::spawn(command).map_err(io::Error::other)
                })
            });
            if started.send(child).is_ok() {
                // Fails as soon as the command is no longer needed.
                let _ = end.recv();
            }
        });
        let ((child, group), first) = result
            .recv()
            .map_err(|_| io::Error::other("the sandbox thread stopped"))??;
        let running = Running {
            first,
            group,
            _thread: Some(keep),
        };
        Ok((child, running))
    }

    /// Runs a command of the runner's own without input to its end and captures
    /// its output. Nothing that it started in the sandbox is left then.
    pub(super) fn output_now(&self, mut command: Command) -> io::Result<Output> {
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        match self.confinement {
            Confinement::Off => command.output(),
            Confinement::Bubblewrap => on_restricted_thread(|| {
                let (child, first) = first_process::start(command, |mut command| command.spawn())?;
                let output = child.wait_with_output()?;
                if let Some(first) = first {
                    first.end()?;
                }
                Ok(output)
            }),
        }
    }

    /// Runs a command without input. `None` if it exceeds the time limit or
    /// writes more than [`MAX_OUTPUT_BYTES`]. Nothing that the command started
    /// in the sandbox is left when this returns.
    pub(super) async fn output(
        &self,
        mut command: Command,
        limit: Duration,
    ) -> io::Result<Option<Output>> {
        command.stdin(Stdio::null());
        let (mut child, mut running) = self.spawn(command)?;
        let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
        let ended = time::timeout(limit, async {
            let (stdout, stderr) = tokio::try_join!(read_limited(stdout), read_limited(stderr))?;
            let status = child.wait().await?;
            io::Result::Ok(Output {
                status,
                stdout,
                stderr,
            })
        })
        .await;
        running.stop()?;
        match ended {
            Ok(Err(error)) if error.kind() != io::ErrorKind::FileTooLarge => Err(error),
            Ok(Ok(output)) => Ok(Some(output)),
            Ok(Err(_)) | Err(_) => Ok(None),
        }
    }

    /// Checks from inside the sandbox that a command can read `own` and none of
    /// the `foreign` files, so that a mistake stops the run before it costs
    /// anything.
    pub(super) async fn verify(
        &self,
        env: &IsolatedEnv,
        cwd: &Path,
        own: &Path,
        foreign: &[(&str, PathBuf)],
    ) -> PilotResult<()> {
        if !self.can_read(env, cwd, own).await? {
            return Err("the sandbox keeps the agent from reading its own checkout".into());
        }
        for (name, path) in foreign {
            if !path.exists() {
                return Err(format!("cannot check the sandbox: no file for {name}").into());
            }
            if self.can_read(env, cwd, path).await? {
                return Err(format!("the sandbox lets the agent read {name}").into());
            }
        }
        Ok(())
    }

    /// Whether a command in the sandbox can read a file.
    async fn can_read(&self, env: &IsolatedEnv, cwd: &Path, path: &Path) -> PilotResult<bool> {
        let mut command = self.command("cat", env, cwd);
        command
            .args([OsStr::new("--"), path.as_os_str()])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let output = self.output(command, CHECK_LIMIT).await?;
        Ok(output.ok_or("a sandbox check timed out")?.status.success())
    }
}

/// A started command. Dropping it kills everything that the command started and
/// waits for it, or without a sandbox, kills everything in its process group.
pub(super) struct Running {
    /// `None` without a sandbox, or if Bubblewrap failed before the program ran.
    first: Option<first_process::FirstProcess>,
    /// Of Bubblewrap itself, with a sandbox. When that ends, its sandbox does.
    group: ProcessGroup,
    /// Ends the thread that started Bubblewrap, and thereby Bubblewrap.
    _thread: Option<mpsc::Sender<()>>,
}

impl Running {
    /// Kills what is left of the command. Fails if the sandbox is not empty
    /// afterwards. The caller must not go on then.
    pub(super) fn stop(&mut self) -> io::Result<()> {
        let ended = self.first.as_ref().map_or(Ok(()), |first| first.end());
        self.group.kill();
        ended
    }
}

/// Reads everything, or fails with `FileTooLarge` above the limit.
async fn read_limited(pipe: Option<impl AsyncRead + Unpin>) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    if let Some(pipe) = pipe {
        let mut pipe = pipe.take(MAX_OUTPUT_BYTES + 1);
        pipe.read_to_end(&mut bytes).await?;
    }
    if bytes.len() as u64 > MAX_OUTPUT_BYTES {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    Ok(bytes)
}

/// Runs `work` on a thread of its own, so that the runner keeps its rights.
fn on_restricted_thread<T: Send>(work: impl FnOnce() -> io::Result<T> + Send) -> io::Result<T> {
    thread::scope(|scope| {
        let thread = scope.spawn(|| restrict_thread().and_then(|()| work()));
        thread
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("the sandbox thread panicked")))
    })
}

/// Restricts this thread and every process that it starts. Each step must work.
#[cfg(target_os = "linux")]
fn restrict_thread() -> io::Result<()> {
    let explain = |step: &str, error: io::Error| io::Error::other(format!("{step}: {error}"));
    keep_no_open_file().map_err(|error| explain("cannot withhold open files", error))?;
    leave_session_keyring().map_err(|error| explain("cannot leave the kernel keyring", error))?;
    refuse_signals_and_sockets()
        .map_err(|error| explain("Landlock from Linux 6.12 or later is missing", error))
}

#[cfg(not(target_os = "linux"))]
fn restrict_thread() -> io::Result<()> {
    Err(io::Error::other("the sandbox exists only on Linux"))
}

/// Stands in for the real module where [`restrict_thread`] refuses every sandbox.
#[cfg(not(target_os = "linux"))]
mod first_process {
    use std::io;
    use std::process::Command;

    pub(super) enum FirstProcess {}

    impl FirstProcess {
        pub(super) fn end(&self) -> io::Result<()> {
            match *self {}
        }
    }

    pub(super) fn options() -> [String; 0] {
        []
    }

    pub(super) fn start<T>(
        _command: Command,
        _spawn: impl FnOnce(Command) -> io::Result<T>,
    ) -> io::Result<(T, Option<FirstProcess>)> {
        super::restrict_thread()?;
        Err(io::Error::other("no sandbox"))
    }
}

/// Keeps programs that start from now on from inheriting any open file except
/// the standard ones. This holds for the whole runner, which passes on no other
/// file on purpose. Its own files stay open.
#[cfg(target_os = "linux")]
fn keep_no_open_file() -> io::Result<()> {
    let flags = libc::CLOSE_RANGE_CLOEXEC;
    // SAFETY: the call takes only numbers and closes no file. It sets a flag that
    // takes effect when a process starts another program.
    let result = unsafe { libc::syscall(libc::SYS_close_range, 3, libc::c_uint::MAX, flags) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Gives this thread a new and empty session keyring in place of the operator's.
#[cfg(target_os = "linux")]
fn leave_session_keyring() -> io::Result<()> {
    let unnamed = std::ptr::null::<libc::c_char>();
    // SAFETY: without a name, the call reads no memory. It changes only the
    // keyring of this thread and of the programs that it starts.
    let keyring =
        unsafe { libc::syscall(libc::SYS_keyctl, libc::KEYCTL_JOIN_SESSION_KEYRING, unnamed) };
    if keyring >= 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    // A kernel without keyrings has nothing to protect.
    if error.raw_os_error() == Some(libc::ENOSYS) {
        Ok(())
    } else {
        Err(error)
    }
}

#[cfg(target_os = "linux")]
fn refuse_signals_and_sockets() -> io::Result<()> {
    use landlock::{
        Access, CompatLevel, Compatible, Ruleset, RulesetAttr, RulesetError, RulesetStatus, Scope,
        ABI,
    };

    let restrict = || -> Result<_, RulesetError> {
        Ruleset::default()
            .set_compatibility(CompatLevel::HardRequirement)
            .scope(Scope::from_all(ABI::V6))?
            .create()?
            .restrict_self()
    };
    match restrict().map_err(io::Error::other)?.ruleset {
        RulesetStatus::FullyEnforced => Ok(()),
        status => Err(io::Error::other(format!("Landlock is {status:?}"))),
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn a_run_needs_every_layer_unless_the_operator_accepts_less() {
        let selected = Confinement::select(false).map_err(|error| error.to_string());
        assert_eq!(selected, Ok(Confinement::Bubblewrap));
        assert_eq!(Confinement::select(true).unwrap(), Confinement::Off);
    }

    /// A command without the sandbox must not start by mistake.
    #[tokio::test]
    async fn only_commands_of_the_sandbox_start_in_it() {
        let env = IsolatedEnv::new("balanced").unwrap();
        let cwd = TempDir::new().unwrap();
        let sandbox = Sandbox::new(Confinement::Bubblewrap, &env, cwd.path());
        assert!(sandbox.spawn(isolated("true", &env, cwd.path())).is_err());
        let command = sandbox.command("true", &env, cwd.path());
        assert!(sandbox.output(command, CHECK_LIMIT).await.is_ok());
    }

    #[tokio::test]
    async fn the_program_keeps_its_arguments_input_and_exit_status() {
        let env = IsolatedEnv::new("balanced").unwrap();
        let cwd = TempDir::new().unwrap();
        let sandbox = Sandbox::new(Confinement::Bubblewrap, &env, cwd.path());
        let mut command = sandbox.command("printf", &env, cwd.path());
        command.args(["%s,", "$HOME; x", ""]).stdout(Stdio::piped());
        let output = sandbox.output(command, CHECK_LIMIT).await.unwrap().unwrap();
        assert_eq!(output.stdout, b"$HOME; x,,");
        for (script, code) in [("exit 3", 3), ("kill -9 $$", 128 + 9)] {
            let mut command = sandbox.command("sh", &env, cwd.path());
            command.args(["-c", script]);
            let output = sandbox.output(command, CHECK_LIMIT).await.unwrap().unwrap();
            assert_eq!(output.status.code(), Some(code), "{script}");
        }
        assert!(sandbox
            .output_now(sandbox.command("no-such-program", &env, cwd.path()))
            .is_ok_and(|output| !output.status.success()));
    }
}
