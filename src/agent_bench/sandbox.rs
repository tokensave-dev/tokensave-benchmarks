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

use std::ffi::OsStr;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use tempfile::TempDir;
use tokio::process::Child;
use tokio::runtime::Handle;
use tokio::time;

use super::{isolated, pinned, PilotResult};
use crate::isolation::IsolatedEnv;
use crate::process::{self, ProcessGroup};

/// How long one self-check may take.
const CHECK_LIMIT: Duration = Duration::from_secs(60);

/// How long the processes of a sandbox may take to end after they are killed.
const STOP_LIMIT: Duration = Duration::from_secs(30);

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
        thread::spawn(|| refuse_signals_and_sockets().map_err(|error| error.to_string()))
            .join()
            .map_err(|_| "the Landlock check panicked")?
            .map_err(|error| format!("Landlock from Linux 6.12 or later is missing ({error})"))?;
        let env = IsolatedEnv::new("balanced")?;
        let cwd = TempDir::with_prefix("tokensave-agent-check-")?;
        let output = Sandbox::new(self, &env, cwd.path())
            .command("true", &env, cwd.path())
            .output()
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

    /// Allows the installed Rust toolchains and the downloaded crates. The rest
    /// of Cargo's directory can hold registry credentials.
    pub(super) fn rust_toolchain(mut self) -> Self {
        let home = std::env::home_dir();
        let directory = |variable: &str, default: &str| {
            std::env::var_os(variable)
                .map(PathBuf::from)
                .or_else(|| home.as_ref().map(|home| home.join(default)))
        };
        self.readable.extend(directory("RUSTUP_HOME", ".rustup"));
        if let Some(cargo) = directory("CARGO_HOME", ".cargo") {
            let needed = ["bin", "registry", "git", "config.toml", "config"];
            self.readable
                .extend(needed.iter().map(|name| cargo.join(name)));
        }
        self
    }

    /// A command that can use only the allowed paths and its own program.
    /// Arguments and variables that are added to it go to the program.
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
        command.args(["--unshare-all", "--die-with-parent", "--new-session"]);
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
        command
            .arg("--chdir")
            .arg(cwd)
            .args([OsStr::new("--"), program]);
        command
    }

    /// Starts a command from [`Self::command`].
    pub(super) fn spawn(&self, command: Command) -> io::Result<(Child, Running)> {
        if self.confinement == Confinement::Off {
            let (child, group) = process::spawn(command).map_err(io::Error::other)?;
            let running = Running {
                group,
                leader: None,
                _thread: None,
            };
            return Ok((child, running));
        }
        if command.get_program() != BUBBLEWRAP {
            return Err(io::Error::other("the command is not from this sandbox"));
        }
        // Landlock restricts one thread and every process that it starts, so the
        // runner itself keeps its rights. The thread lives as long as the
        // command, because `--die-with-parent` refers to the thread.
        let runtime = Handle::current();
        let (started, result) = mpsc::channel();
        let (keep, end) = mpsc::channel::<()>();
        thread::spawn(move || {
            let child = refuse_signals_and_sockets().and_then(|()| {
                let _guard = runtime.enter();
                process::spawn(command).map_err(io::Error::other)
            });
            if started.send(child).is_ok() {
                // Fails as soon as the command is no longer needed.
                let _ = end.recv();
            }
        });
        let (child, group) = result
            .recv()
            .map_err(|_| io::Error::other("the sandbox thread stopped"))??;
        let running = Running {
            leader: child.id(),
            group,
            _thread: Some(keep),
        };
        Ok((child, running))
    }

    /// Runs a command without input. `None` if it exceeds the limit. Nothing
    /// that the command started in the sandbox is left when this returns.
    pub(super) async fn output(
        &self,
        mut command: Command,
        limit: Duration,
    ) -> io::Result<Option<Output>> {
        command.stdin(Stdio::null());
        let (child, mut running) = self.spawn(command)?;
        let mut output = pin!(child.wait_with_output());
        match time::timeout(limit, &mut output).await {
            Ok(output) => output.map(Some),
            Err(_) => {
                running.stop(output).await?;
                Ok(None)
            }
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

/// A started command. Dropping it kills everything that the command started,
/// or without a sandbox, everything in its process group.
pub(super) struct Running {
    group: ProcessGroup,
    /// Bubblewrap itself. `None` without a sandbox.
    leader: Option<u32>,
    _thread: Option<mpsc::Sender<()>>,
}

impl Running {
    /// Kills the command. In a sandbox, also waits until nothing of it is left,
    /// which is when `ended` completes.
    pub(super) async fn stop<T>(
        &mut self,
        ended: impl Future<Output = io::Result<T>>,
    ) -> io::Result<()> {
        let Some(leader) = self.leader else {
            self.group.kill();
            return Ok(());
        };
        // The first process of the sandbox. The kernel ends all others with it,
        // and only then does Bubblewrap see its end and exit.
        let children = std::fs::read_to_string(format!("/proc/{leader}/task/{leader}/children"))?;
        kill_all(&children);
        time::timeout(STOP_LIMIT, ended)
            .await
            .map_err(|_| io::Error::other("processes of a sandbox did not end"))??;
        Ok(())
    }
}

fn kill_all(processes: &str) {
    #[cfg(unix)]
    for process in processes.split_whitespace().flat_map(str::parse) {
        use nix::sys::signal::{kill, Signal};
        // It may have ended by itself.
        let _ = kill(nix::unistd::Pid::from_raw(process), Signal::SIGKILL);
    }
    #[cfg(not(unix))]
    let _ = processes;
}

/// Restricts this thread and every process that it starts.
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

#[cfg(not(target_os = "linux"))]
fn refuse_signals_and_sockets() -> io::Result<()> {
    Err(io::Error::other("Landlock exists only on Linux"))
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
}
