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
use super::{
    isolated, program_sha256, trial_checkout, Arm, Baseline, Model, PilotResult, PlanOptions,
    TaskId, Trial,
};
use crate::isolation::IsolatedEnv;

const CODEX_SHA: &str = "edfc602904a8b44824d8741ee1c38574ba880734157e17181de72aa56deac316";
const SERVER_SHA: &str = "332de0b0c3114fd54bdcadef960e2486693f9b3e1fab6c5e1995f594f5e75cc8";
const PREVIOUS_SERVER_SHA: &str =
    "3aaf809ba54a9be0c591bd196500d8dd98f56d829e27c8d51770e7edf4b2267e";
const HELIX_SEED: u64 = 948;
const HELIX_REVISION: &str = "a05c151bb6e8e9c65ec390b0ae2afe7a5efd619b";

fn release_schedule(previous: &Path) -> PilotResult<Vec<Trial>> {
    // Reuse the runner's ordering. Its Claude model and dollar limits are
    // irrelevant to the offline fixture and do not determine a Codex budget.
    let plan = PlanOptions {
        task: TaskId::HelixHomePathCallers,
        guided: false,
        compare_rules: None,
        skill: None,
        previous_tokensave: Some(previous.to_owned()),
        arms: None,
        repetitions: 1,
        seed: HELIX_SEED,
        trial_budget_cents: None,
        total_budget_cents: None,
        model: Model::default(),
    };
    assert_eq!(plan.task.task().revision, HELIX_REVISION);
    let (schedule, _) = plan.schedule()?;
    assert_eq!(
        schedule.iter().map(|trial| trial.arm).collect::<Vec<_>>(),
        [Arm::Baseline, Arm::TokensaveGuided, Arm::TokensavePrevious]
    );
    assert!(schedule.iter().all(|trial| trial.repetition == 0));
    Ok(schedule)
}

fn guidance(server: &Path) -> PilotResult<String> {
    let env = IsolatedEnv::new("balanced")?;
    let checkout = TempDir::new()?;
    let codex_home = env.root().join("codex");
    fs::create_dir(&codex_home)?;
    let output = isolated(server, &env, checkout.path())
        .env("CODEX_HOME", &codex_home)
        .args(["install", "--agent", "codex", "--git-hook", "no"])
        .output()?;
    if !output.status.success() {
        return Err("failed to install the release's Codex guidance in scratch".into());
    }
    Ok(fs::read_to_string(codex_home.join("AGENTS.md"))?)
}

const CODEX_FLAGS: &[&str] = &[
    "--strict-config",
    "--ephemeral",
    "--ignore-rules",
    "--no-subagents",
    "--json",
    "--sandbox",
    "read-only",
    "-c",
    "approval_policy=\"never\"",
    "-c",
    "web_search=\"disabled\"",
];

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
    let previous = fs::canonicalize(
        env::var_os("TOKENSAVE_PREVIOUS_BIN").ok_or("missing TOKENSAVE_PREVIOUS_BIN")?,
    )?;
    assert_eq!(program_sha256(&codex)?, CODEX_SHA);
    assert_eq!(program_sha256(&server)?, SERVER_SHA);
    assert_eq!(program_sha256(&previous)?, PREVIOUS_SERVER_SHA);
    let schedule = release_schedule(&previous)?;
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
    for Trial { arm, .. } in schedule {
        let release = match arm {
            Arm::Baseline => None,
            Arm::TokensaveGuided => Some(server.as_path()),
            Arm::TokensavePrevious => Some(previous.as_path()),
            _ => return Err("unexpected arm in the Helix release schedule".into()),
        };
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
        let expected_guidance = if let Some(server) = release {
            let init = isolated(server, &home, cwd)
                .args(["init", "--no-git-hook"])
                .output()?;
            assert!(init.status.success() && cwd.join(".tokensave").is_dir());
            sandbox = sandbox.read(server);
            let config = toml::toml! {
                [mcp_servers.tokensave]
                command = (server.to_str().ok_or("invalid server path")?)
                args = ["serve"]
                required = true
                enabled_tools = ["tokensave_search"]
            };
            fs::write(codex_home.join("config.toml"), toml::to_string(&config)?)?;
            // Only transfer the instructions. The install's hooks and tool
            // approvals must not alter model behavior in the comparison.
            let rules = guidance(server)?;
            fs::write(codex_home.join("AGENTS.md"), &rules)?;
            rules
        } else {
            String::new()
        };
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
            .arg(serde_json::to_string(expected_guidance.trim())?)
            .args(CODEX_FLAGS)
            .args([
                "--model",
                "offline-fixture",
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
