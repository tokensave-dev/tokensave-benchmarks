//! Offline compatibility check for Codex CLI. No model or account access.

use std::env;
use std::fs;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tempfile::TempDir;

use super::grader;
use super::leak_controls;
use super::sandbox::{Confinement, Sandbox};
use super::{isolated, program_sha256, trial_checkout, Arm, Baseline, PilotResult};
use crate::isolation::IsolatedEnv;

const CODEX_SHA: &str = "edfc602904a8b44824d8741ee1c38574ba880734157e17181de72aa56deac316";
const SERVER_SHA: &str = "332de0b0c3114fd54bdcadef960e2486693f9b3e1fab6c5e1995f594f5e75cc8";

/// Consume the expected events in order. Never print or persist the stream,
/// thread IDs, tool results, prompts or answers.
fn answer(bytes: &[u8], arm: Arm) -> PilotResult<String> {
    let mut lines = std::str::from_utf8(bytes)?.lines();
    let mut next = |kind, item| -> PilotResult<Value> {
        let event: Value = serde_json::from_str(lines.next().ok_or("short Codex stream")?)?;
        if event["type"].as_str() != Some(kind) || event["item"]["type"].as_str() != item {
            return Err("unexpected Codex event".into());
        }
        Ok(event)
    };
    next("thread.started", None)?;
    // The local provider deliberately has no model catalog. Accept exactly
    // the pinned CLI's startup notice, never a generic error event.
    let warning = next("item.completed", Some("error"))?;
    if warning["item"]["message"]
        != "Model metadata for `offline-fixture` not found. \
        Defaulting to fallback metadata; this can degrade performance and cause issues."
    {
        return Err("unexpected Codex startup warning".into());
    }
    next("turn.started", None)?;
    let (input, output) = if arm.indexed() {
        let started = next("item.started", Some("mcp_tool_call"))?;
        let end = next("item.completed", Some("mcp_tool_call"))?;
        let item = &end["item"];
        if item["status"] != "completed"
            || item["server"] != "tokensave"
            || item["tool"] != "tokensave_search"
            || item["id"].as_str().is_none()
            || item["id"] != started["item"]["id"]
        {
            return Err("unexpected MCP result".into());
        }
        (70, 25)
    } else {
        (60, 20)
    };
    let message = next("item.completed", Some("agent_message"))?;
    let completed = next("turn.completed", None)?;
    let usage = &completed["usage"];
    if usage["input_tokens"] != input
        || usage["output_tokens"] != output
        || usage["cached_input_tokens"] != 5
        || usage["reasoning_output_tokens"] != 2
        || lines.next().is_some()
    {
        return Err("unexpected Codex usage or trailing event".into());
    }
    Ok(message["item"]["text"]
        .as_str()
        .ok_or("missing answer")?
        .to_owned())
}

#[tokio::test]
#[ignore = "requires pinned Linux Codex and TokenSave CLI programs"]
async fn codex_uses_only_the_offline_fixture() -> PilotResult<()> {
    let codex = fs::canonicalize(env::var_os("CODEX_BIN").ok_or("missing CODEX_BIN")?)?;
    let server = fs::canonicalize(env::var_os("TOKENSAVE_BIN").ok_or("missing TOKENSAVE_BIN")?)?;
    assert_eq!(program_sha256(&codex)?, CODEX_SHA);
    assert_eq!(program_sha256(&server)?, SERVER_SHA);
    let confinement = Confinement::select(false)?;
    let setup = IsolatedEnv::new("balanced")?;
    let source = TempDir::new()?;
    let revision = leak_controls::sample_repository(&setup, source.path());
    let tools = TempDir::new()?;
    let fixture = tools.path().join("mock");
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/agent_bench/testdata/codex_mock.rs");
    let output = isolated("rustc", &setup, tools.path())
        .args(["--edition=2021"])
        .arg(file)
        .arg("-o")
        .arg(&fixture)
        .output()?;
    assert!(output.status.success(), "fixture build failed: {output:?}");
    for arm in [Arm::Baseline, Arm::Tokensave] {
        let home = IsolatedEnv::new("balanced")?;
        let trial = TempDir::new()?;
        let cwd = trial.path();
        trial_checkout(&setup, cwd, source.path(), &revision)?;
        let baseline = Baseline::keep(cwd, &revision, confinement)?;
        let codex_home = home.root().join("codex");
        fs::create_dir(&codex_home)?;
        let tmp = home.root().join("temporary");
        fs::create_dir(&tmp)?;
        let mut sandbox = Sandbox::new(confinement, &home, cwd).read(&codex);
        if arm.indexed() {
            let init = isolated(&server, &home, cwd)
                .args(["init", "--no-git-hook"])
                .output()?;
            assert!(init.status.success() && cwd.join(".tokensave").is_dir());
            sandbox = sandbox.read(&server);
            let config = toml::toml! {
                [mcp_servers.tokensave]
                command = (server.to_str().ok_or("invalid server path")?)
                args = ["serve"]
                required = true
                enabled_tools = ["tokensave_search"]
            };
            fs::write(codex_home.join("config.toml"), toml::to_string(&config)?)?;
        }
        let foreign = [
            ("runner", env::current_exe()?),
            ("operator home", setup.home.join(".tokensave/config.toml")),
            ("source", source.path().join(".git/HEAD")),
        ];
        sandbox
            .verify(&home, cwd, &cwd.join(".git/HEAD"), &foreign)
            .await?;
        let mut command = sandbox.command(&fixture, &home, cwd);
        command
            .env_remove("RUSTUP_HOME")
            .env("CODEX_HOME", codex_home)
            .env("TMPDIR", &tmp)
            .env("TEMP", &tmp)
            .env("TMP", &tmp)
            .arg(&codex)
            .args([
                "--strict-config",
                "--ephemeral",
                "--ignore-rules",
                "--no-subagents",
                "--json",
                "--sandbox",
                "read-only",
                "--model",
                "offline-fixture",
                "-c",
                "approval_policy=\"never\"",
                "-c",
                "web_search=\"disabled\"",
                "Name the function in src/lib.rs as a JSON list of path::function entries.",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let output = sandbox
            .output(command, Duration::from_secs(30))
            .await?
            .ok_or("mock timed out")?;
        assert!(
            output.status.success(),
            "offline Codex control failed for {arm:?}"
        );
        let response = answer(&output.stdout, arm)?;
        let grade =
            grader::grade_answer(cwd, &setup, &baseline, &response, &["src/lib.rs::double"])?;
        assert_eq!(grade.0, "pass");
    }
    Ok(())
}
