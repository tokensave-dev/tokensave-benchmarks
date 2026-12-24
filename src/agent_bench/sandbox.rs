//! Keeps agent sessions and graded code inside their own trial.
//!
//! Claude Code confines its file tools to the checkout, but the TokenSave
//! server that it starts can open any project on the machine, and a grader
//! runs code that the agent wrote. Landlock confines all of them the same way,
//! without privileges. A process may read the system, the programs it needs and
//! its own trial, and may write only its own trial. File names stay visible to
//! a process that already knows them. Contents and directory listings do not.

use std::error::Error;
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::Duration;

use tokio::process::Child;
use tokio::runtime::Handle;
use tokio::time;

use super::{isolated, pinned, PilotResult};
use crate::isolation::IsolatedEnv;
use crate::process::{self, ProcessGroup};

/// How long one self-check may take.
const CHECK_LIMIT: Duration = Duration::from_secs(60);

/// Directories that programs need and that hold no evaluation material.
const SYSTEM: [&str; 9] = [
    "/usr", "/bin", "/sbin", "/lib", "/lib32", "/lib64", "/etc", "/proc", "/sys",
];

/// Devices without contents. `/dev/shm` is left out, because sessions could
/// share files there.
const DEVICES: [&str; 8] = [
    "/dev/null",
    "/dev/zero",
    "/dev/full",
    "/dev/random",
    "/dev/urandom",
    "/dev/tty",
    "/dev/ptmx",
    "/dev/pts",
];

/// What stops a process from leaving its trial.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Confinement {
    /// The kernel refuses every path that the trial does not need.
    Landlock,
    /// Nothing. Only for systems without Landlock, and never the default.
    Off,
}

impl Confinement {
    /// Fails if the system cannot confine a process, unless the operator
    /// accepted that.
    pub(super) fn select(allow_unsandboxed: bool) -> PilotResult<Self> {
        if allow_unsandboxed {
            return Ok(Self::Off);
        }
        let sandbox = Sandbox {
            confinement: Self::Landlock,
            readable: Vec::new(),
            writable: Vec::new(),
        };
        sandbox.enter_and(|| Ok(())).map_err(|error| {
            format!(
                "cannot confine agents to their trial: {error}. This needs Linux 6.2 or later \
                 with Landlock. --allow-unsandboxed runs without it, and the records say so"
            )
        })?;
        Ok(Self::Landlock)
    }

    /// The strongest confinement that the tests can expect on this system.
    #[cfg(test)]
    pub(super) fn for_tests() -> Self {
        if cfg!(target_os = "linux") {
            Self::Landlock
        } else {
            Self::Off
        }
    }

    /// The name in the manifest.
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Landlock => "landlock",
            Self::Off => "none",
        }
    }
}

/// The paths that one process and its children may use.
#[derive(Debug, Clone)]
pub(super) struct Sandbox {
    confinement: Confinement,
    readable: Vec<PathBuf>,
    writable: Vec<PathBuf>,
}

impl Sandbox {
    /// Allows the system, and both directories of a trial with full access.
    pub(super) fn new(confinement: Confinement, env: &IsolatedEnv, cwd: &Path) -> Self {
        let mut readable: Vec<PathBuf> = SYSTEM.iter().map(PathBuf::from).collect();
        // Often a link into `/run`, which is not allowed as a whole.
        readable.extend(Path::new("/etc/resolv.conf").canonicalize());
        let mut writable: Vec<PathBuf> = DEVICES.iter().map(PathBuf::from).collect();
        writable.extend([env.root().to_owned(), cwd.to_owned()]);
        Self {
            confinement,
            readable,
            writable,
        }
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
            // Lock files, which hold no data.
            let locks = [".package-cache", ".package-cache-mutate"];
            self.writable
                .extend(locks.iter().map(|name| cargo.join(name)));
        }
        self
    }

    /// Starts a command that can use only the allowed paths and its own
    /// program. Dropping the group kills everything that it started.
    pub(super) fn spawn(&self, command: Command) -> io::Result<(Child, ProcessGroup)> {
        let sandbox = self.clone().read(pinned(Path::new(command.get_program())));
        let runtime = Handle::current();
        sandbox.enter_and(move || {
            let _guard = runtime.enter();
            process::spawn(command).map_err(io::Error::other)
        })
    }

    /// Runs a command without input. `None` if it exceeds the limit. Nothing
    /// that the command started is left when this returns.
    pub(super) async fn output(
        &self,
        mut command: Command,
        limit: Duration,
    ) -> io::Result<Option<Output>> {
        command.stdin(Stdio::null());
        let (child, _group) = self.spawn(command)?;
        match time::timeout(limit, child.wait_with_output()).await {
            Ok(output) => output.map(Some),
            Err(_) => Ok(None),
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
        let mut command = isolated("cat", env, cwd);
        command
            .args([OsStr::new("--"), path.as_os_str()])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let output = self.output(command, CHECK_LIMIT).await?;
        Ok(output.ok_or("a sandbox check timed out")?.status.success())
    }

    /// Runs `start` on a thread of its own that enters the sandbox first.
    /// Landlock restricts one thread and every process that it starts, so the
    /// runner itself keeps its access.
    fn enter_and<T: Send>(&self, start: impl FnOnce() -> io::Result<T> + Send) -> io::Result<T> {
        thread::scope(|scope| {
            let started = scope.spawn(|| {
                self.enter()
                    .map_err(|error| io::Error::other(error.to_string()))?;
                start()
            });
            started
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("the sandbox thread panicked")))
        })
    }

    #[cfg(target_os = "linux")]
    fn enter(&self) -> Result<(), Box<dyn Error>> {
        use landlock::{
            Access, AccessFs, CompatLevel, Compatible, PathBeneath, PathFd, Ruleset, RulesetAttr,
            RulesetCreatedAttr, RulesetStatus, ABI,
        };

        if self.confinement == Confinement::Off {
            return Ok(());
        }
        // The first version that also covers truncating files.
        let abi = ABI::V3;
        let mut ruleset = Ruleset::default()
            .set_compatibility(CompatLevel::HardRequirement)
            .handle_access(AccessFs::from_all(abi))?
            .create()?;
        for (paths, access) in [
            (&self.readable, AccessFs::from_read(abi)),
            (&self.writable, AccessFs::from_all(abi)),
        ] {
            for path in paths.iter().filter(|path| path.exists()) {
                let access = if path.is_dir() {
                    access
                } else {
                    access & AccessFs::from_file(abi)
                };
                ruleset = ruleset.add_rule(PathBeneath::new(PathFd::new(path)?, access))?;
            }
        }
        match ruleset.restrict_self()?.ruleset {
            RulesetStatus::FullyEnforced => Ok(()),
            status => Err(format!("Landlock is {status:?}").into()),
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn enter(&self) -> Result<(), Box<dyn Error>> {
        match self.confinement {
            Confinement::Off => Ok(()),
            Confinement::Landlock => Err("Landlock exists only on Linux".into()),
        }
    }
}
