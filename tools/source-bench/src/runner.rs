//! Builds `tokensave-bench` in a prepared workspace and runs it.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{backend, cargo, run, Prepared, Result};

const NAME: &str = "tokensave-bench";

/// Suites that test a program and accept `tokensave-bench` as that program.
/// The others that need one work only with the real CLI, or compare two.
const TESTS_A_SERVER: [&str; 5] = [
    "corpus",
    "mcp-calls",
    "mcp-footprint",
    "mcp-load",
    "mcp-probe",
];
const TESTS_A_PROGRAM: &str = "retrieval-repos";

/// A built runner that reports the prepared commits.
pub(crate) struct Runner {
    pub(crate) path: PathBuf,
    pub(crate) build: Value,
}

impl Prepared {
    /// Builds the runner, copies it out of the shared build directory, where
    /// another build could replace it, and checks which commits it contains.
    pub(crate) fn build(&self, target: &Path) -> Result<Runner> {
        self.compile(target)
            .map_err(|error| self.failed(&error.to_string()).into())
    }

    fn compile(&self, target: &Path) -> Result<Runner> {
        let mut command = cargo();
        command
            .current_dir(self.directory.join("benchmarks"))
            .args(["build", "--locked", "--release", "--bin", NAME])
            .args(["--no-default-features", "--features", self.tier.name()])
            .arg("--message-format=json-render-diagnostics")
            .arg("--target-dir")
            .arg(target);
        if self.patched {
            command.args(["--config", ".cargo/patched-libsql.toml"]);
        }
        if self.offline {
            command.arg("--offline");
        }
        // Cargo's messages for programs go to stdout, and the rest to stderr.
        let output = command
            .stdin(Stdio::null())
            .stderr(Stdio::inherit())
            .output()?;
        if !output.status.success() {
            return Err(format!("the build stopped with {}", output.status).into());
        }
        let built = executable(&output.stdout).ok_or("Cargo did not report the built runner")?;
        let path = self
            .directory
            .join(built.file_name().ok_or("the built runner has no name")?);
        fs::copy(&built, &path)?;
        let build = self.verify(&path)?;
        // Kept beside the runner and sources.json, so that the source folders
        // can be deleted.
        fs::copy(self.lockfile(), self.directory.join("Cargo.lock"))?;
        Ok(Runner { path, build })
    }

    fn lockfile(&self) -> PathBuf {
        self.directory.join("benchmarks/Cargo.lock")
    }

    fn verify(&self, runner: &Path) -> Result<Value> {
        let mut info: Value = serde_json::from_slice(&run(Command::new(runner).arg("info"))?)?;
        let build = info["build"].take();
        let lock_sha256 = hex::encode(Sha256::digest(fs::read(self.lockfile())?));
        for (field, expected) in [
            ("dependencies", "source"),
            ("core_revision", &self.core_sha),
            ("mcp_revision", &self.mcp_sha),
            ("bench_repo_commit", &self.bench_sha),
            ("cargo_lock_sha256", &lock_sha256),
            ("feature_tier", self.tier.name()),
            ("db_backend_kind", backend(self.patched)),
        ] {
            let found = &build[field];
            if found != expected {
                return Err(format!("the runner reports {field} {found}, not {expected}").into());
            }
        }
        Ok(build)
    }

    pub(crate) fn failed(&self, error: &str) -> String {
        format!("Core {}, MCP {}: {error}", self.core_sha, self.mcp_sha)
    }
}

impl Runner {
    /// Runs the benchmark with the current directory, stdin and stdout of this
    /// process. On Unix it replaces this process, so that signals reach it and
    /// its exit code is passed on, and this only returns if it cannot start.
    pub(crate) fn run(&self, prepared: &Prepared, arguments: &[OsString]) -> Result<i32> {
        let mut command = Command::new(&self.path);
        command
            .args(arguments)
            .args(self.own_program(&prepared.directory.join("Cargo.lock"), arguments))
            // Some suites would test this program instead of the built one.
            .env_remove("TOKENSAVE_BIN");
        eprintln!("{}", prepared.failed(&format!("starting {NAME}")));
        let could_not_start = |error| prepared.failed(&format!("could not start {NAME}: {error}"));
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            Err(could_not_start(command.exec()).into())
        }
        #[cfg(not(unix))]
        {
            let status = command.status().map_err(could_not_start)?;
            if !status.success() {
                let stopped = format!("{NAME} stopped with {status}");
                eprintln!("{}", prepared.failed(&stopped));
            }
            Ok(status.code().unwrap_or(1))
        }
    }

    /// Arguments that make a suite test the built runner, if the command does
    /// not name a program.
    pub(crate) fn own_program(&self, lockfile: &Path, arguments: &[OsString]) -> Vec<OsString> {
        let Some(suite) = arguments.first().and_then(|suite| suite.to_str()) else {
            return Vec::new();
        };
        let describes_build = TESTS_A_SERVER.contains(&suite);
        if !describes_build && suite != TESTS_A_PROGRAM {
            return Vec::new();
        }
        if has_option(arguments, "--external-bin") || has_option(arguments, "--binary") {
            eprintln!("{suite} tests the program that you pass, not the one built here.");
            return Vec::new();
        }
        let text = |field: &str| OsString::from(self.build[field].as_str().unwrap_or("unknown"));
        // "rustc 1.95.0 (59807616e 2026-04-14)"
        let rustc = self.build["rustc_version"].as_str().unwrap_or("unknown");
        let rustc = rustc.split(' ').nth(1).unwrap_or(rustc);
        let mut added = vec!["--external-bin".into(), self.path.clone().into_os_string()];
        if describes_build {
            for (option, value) in [
                ("--features", text("feature_tier")),
                ("--db-backend", text("db_backend_kind")),
                ("--extraction-mode", text("extraction_mode")),
                ("--lockfile", lockfile.into()),
                ("--rustc-version", rustc.into()),
            ] {
                if !has_option(arguments, option) {
                    added.extend([option.into(), value]);
                }
            }
        }
        added
    }
}

/// Whether an option is given, as `--option value` or `--option=value`.
fn has_option(arguments: &[OsString], option: &str) -> bool {
    arguments.iter().any(|argument| {
        let name = argument.to_str().and_then(|text| text.split('=').next());
        argument == OsStr::new(option) || name == Some(option)
    })
}

fn executable(messages: &[u8]) -> Option<PathBuf> {
    messages
        .split(|byte| *byte == b'\n')
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .filter(|message| message["target"]["name"] == NAME)
        .find_map(|message| message["executable"].as_str().map(PathBuf::from))
}
