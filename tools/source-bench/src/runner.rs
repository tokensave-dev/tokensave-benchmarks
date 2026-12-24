//! Builds `tokensave-bench` in a prepared workspace and runs it.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};

use serde_json::Value;

use crate::{backend, cargo, run, Prepared, Result};

const RUNNER: &str = "tokensave-bench";

impl Prepared {
    /// Builds the runner and returns its exit code. The benchmark gets the
    /// current directory, stdin and stdout of this process.
    pub(crate) fn build_and_run(&self, target: &Path, arguments: &[OsString]) -> Result<i32> {
        let runner = self.build(target)?;
        let status = Command::new(&runner)
            .args(arguments)
            .status()
            .map_err(|error| self.failed(&format!("could not start {RUNNER}: {error}")))?;
        if !status.success() {
            eprintln!(
                "{}",
                self.failed(&format!("{RUNNER} stopped with {status}"))
            );
        }
        Ok(exit_code(status))
    }

    /// Builds the runner, copies it out of the shared build directory, where
    /// another build could replace it, and checks which commits it contains.
    pub(crate) fn build(&self, target: &Path) -> Result<PathBuf> {
        self.compile(target)
            .map_err(|error| self.failed(&error.to_string()).into())
    }

    fn compile(&self, target: &Path) -> Result<PathBuf> {
        let mut command = cargo();
        command
            .current_dir(self.directory.join("benchmarks"))
            .args(["build", "--locked", "--release", "--bin", RUNNER])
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
        let runner = self
            .directory
            .join(built.file_name().ok_or("the built runner has no name")?);
        fs::copy(&built, &runner)?;
        self.verify(&runner)?;
        Ok(runner)
    }

    fn verify(&self, runner: &Path) -> Result<()> {
        let info: Value = serde_json::from_slice(&run(Command::new(runner).arg("info"))?)?;
        for (field, expected) in [
            ("core_revision", self.core_sha.as_str()),
            ("mcp_revision", self.mcp_sha.as_str()),
            ("feature_tier", self.tier.name()),
            ("db_backend_kind", backend(self.patched)),
        ] {
            let found = &info["build"][field];
            if found != expected {
                return Err(format!("the runner reports {field} {found}, not {expected}").into());
            }
        }
        Ok(())
    }

    fn failed(&self, error: &str) -> String {
        format!("Core {}, MCP {}: {error}", self.core_sha, self.mcp_sha)
    }
}

fn executable(messages: &[u8]) -> Option<PathBuf> {
    messages
        .split(|byte| *byte == b'\n')
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .filter(|message| message["target"]["name"] == RUNNER)
        .find_map(|message| message["executable"].as_str().map(PathBuf::from))
}

/// The exit code, or as in a shell 128 plus the signal that ended the program.
fn exit_code(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return 128 + signal;
        }
    }
    status.code().unwrap_or(1)
}
