//! Size of what the TokenSave server under test offers before any tool call.

use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};

use super::first_process::StdioConfig;
use super::sandbox::{Sandbox, SandboxStdin, SandboxStdout};
use super::trace::TOKENSAVE_TOOL_PREFIX;
use super::PilotResult;

/// Starts the server in the sandbox, reads its instructions and tool list, and
/// stops it. Fails if a search returns an error, for example because the
/// server cannot open its index there.
pub(super) async fn measure(
    sandbox: &Sandbox,
    mut server: Command,
    limit: Duration,
    allowed: &[&str],
    denied: &[&str],
) -> PilotResult<Value> {
    server
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let (mut child, mut running) = sandbox.spawn(
        server,
        StdioConfig {
            stdin: true,
            stdout: true,
            stderr: false,
        },
    )?;
    let mut stdin = child.stdin.take().ok_or("missing server stdin")?;
    let mut lines = BufReader::new(child.stdout.take().ok_or("missing server stdout")?).lines();
    let listed = tokio::time::timeout(limit, async {
        let initialized = request(
            &mut stdin,
            &mut lines,
            1,
            "initialize",
            json!({"protocolVersion": "2025-03-26", "capabilities": {},
                "clientInfo": {"name": "tokensave-bench", "version": env!("CARGO_PKG_VERSION")}}),
        )
        .await?;
        send(
            &mut stdin,
            &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        )
        .await?;
        let listed = request(&mut stdin, &mut lines, 2, "tools/list", json!({})).await?;
        if !listed["nextCursor"].is_null() {
            return Err("the server returned its tool list in pages".into());
        }
        let search = json!({"name": "tokensave_search", "arguments": {"query": "main"}});
        let found = request(&mut stdin, &mut lines, 3, "tools/call", search).await?;
        if found["isError"] == true {
            return Err(format!("tokensave_search failed: {}", found["content"]).into());
        }
        PilotResult::Ok((initialized, listed))
    })
    .await;
    running.stop()?;
    let (initialized, listed) =
        listed.map_err(|_| "timed out measuring the server footprint")??;
    let tools = listed["tools"].as_array().ok_or("missing tool list")?;
    Ok(summarize(
        initialized["instructions"].as_str().unwrap_or_default(),
        tools,
        allowed,
        denied,
    ))
}

async fn send(stdin: &mut SandboxStdin, message: &Value) -> PilotResult<()> {
    stdin.write_all(format!("{message}\n").as_bytes()).await?;
    stdin.flush().await?;
    Ok(())
}

async fn request(
    stdin: &mut SandboxStdin,
    lines: &mut Lines<BufReader<SandboxStdout>>,
    id: u64,
    method: &str,
    params: Value,
) -> PilotResult<Value> {
    let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
    send(stdin, &message).await?;
    while let Some(line) = lines.next_line().await? {
        let Ok(mut response) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if response["id"] == id && response.get("method").is_none() {
            if !response["error"].is_null() {
                return Err(format!("{method} failed: {}", response["error"]).into());
            }
            return Ok(response["result"].take());
        }
    }
    Err(format!("the server closed before answering {method}").into())
}

/// Bytes of the fields a client can pass to the model. Annotations and `_meta`
/// are addressed to the client.
fn model_bytes(tool: &Value) -> usize {
    json!({"name": tool["name"], "description": tool["description"],
        "input_schema": tool["inputSchema"]})
    .to_string()
    .len()
}

fn summarize(instructions: &str, tools: &[Value], allowed: &[&str], denied: &[&str]) -> Value {
    let server = TOKENSAVE_TOOL_PREFIX.trim_end_matches("__");
    let offered: Vec<&Value> = tools
        .iter()
        .filter(|tool| {
            let name = format!(
                "{TOKENSAVE_TOOL_PREFIX}{}",
                tool["name"].as_str().unwrap_or_default()
            );
            let lists = |names: &[&str]| names.iter().any(|entry| *entry == name);
            (allowed.contains(&server) || lists(allowed)) && !lists(denied)
        })
        .collect();
    let group = |tools: &[&Value]| {
        json!({
            "tools": tools.len(),
            "serialized_bytes": tools.iter().map(|tool| tool.to_string().len()).sum::<usize>(),
            "model_field_bytes": tools.iter().map(|tool| model_bytes(tool)).sum::<usize>(),
        })
    };
    let (always, deferred): (Vec<&Value>, Vec<&Value>) = offered
        .iter()
        .partition(|tool| tool["_meta"]["anthropic/alwaysLoad"] == true);
    let by_tool: serde_json::Map<String, Value> = offered
        .iter()
        .map(|tool| {
            (
                tool["name"].as_str().unwrap_or("unknown").to_owned(),
                model_bytes(tool).into(),
            )
        })
        .collect();
    json!({
        "instructions_bytes": instructions.len(),
        "listed": group(&tools.iter().collect::<Vec<_>>()),
        "offered": group(&offered),
        "always_loaded": group(&always),
        "deferred": group(&deferred),
        "model_field_bytes_by_tool": by_tool,
    })
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::super::sandbox::Confinement;
    use super::*;
    use crate::isolation::IsolatedEnv;

    fn tool(name: &str, always: bool) -> Value {
        json!({"name": name, "description": "é", "inputSchema": {},
            "annotations": {"title": "not sent to the model"},
            "_meta": {"anthropic/alwaysLoad": always}})
    }

    #[test]
    fn separates_offered_tools_and_model_fields() {
        let tools = [
            tool("search", true),
            tool("read", false),
            tool("edit", false),
        ];
        let read_only = ["mcp__tokensave__search", "mcp__tokensave__read"];
        let result = summarize("abc", &tools, &read_only, &["mcp__tokensave__edit"]);
        assert_eq!(result["instructions_bytes"], 3);
        assert_eq!(result["listed"]["tools"], 3);
        assert_eq!(result["offered"]["tools"], 2);
        assert_eq!(result["always_loaded"]["tools"], 1);
        assert_eq!(result["deferred"]["tools"], 1);
        let search = r#"{"name":"search","description":"é","input_schema":{}}"#;
        assert_eq!(result["model_field_bytes_by_tool"]["search"], search.len());
        assert_eq!(
            result["always_loaded"]["serialized_bytes"],
            tools[0].to_string().len()
        );

        // The bare server name allows every tool that is not denied.
        let all = summarize("", &tools, &["mcp__tokensave"], &["mcp__tokensave__edit"]);
        assert_eq!(all["offered"]["tools"], 2);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reports_server_errors_and_early_exit() {
        let env = IsolatedEnv::new("balanced").unwrap();
        let cwd = TempDir::new().unwrap();
        let sandbox = Sandbox::new(Confinement::for_tests(), &env, cwd.path());
        let run = |script: &str| {
            let mut command = sandbox.command("sh", &env, cwd.path());
            command.args(["-c", script]);
            measure(&sandbox, command, Duration::from_secs(5), &[], &[])
        };
        let error = r#"read x; echo '{"jsonrpc":"2.0","id":1,"error":{"message":"no index"}}'"#;
        let message = run(error).await.unwrap_err().to_string();
        assert!(message.contains("no index"), "{message}");
        assert!(run("read x").await.is_err());
        let answers = r#"read x; echo '{"id":1,"result":{"instructions":"hello"}}'; read x; read x
            echo '{"id":2,"result":{"tools":[]}}'; read x; echo '{"id":3,"result":{}}'"#;
        assert_eq!(run(answers).await.unwrap()["instructions_bytes"], 5);
        // The server starts, but cannot use its index.
        let broken = answers.replace(
            r#""id":3,"result":{}"#,
            r#""id":3,"result":{"isError":true,"content":"closed index"}"#,
        );
        let message = run(&broken).await.unwrap_err().to_string();
        assert!(message.contains("closed index"), "{message}");
    }
}
