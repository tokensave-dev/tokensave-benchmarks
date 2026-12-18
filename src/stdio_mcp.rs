use std::io;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::time::timeout;

use crate::isolation::IsolatedEnv;

pub(crate) struct StdioMcp {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    next_id: u64,
}

impl StdioMcp {
    pub(crate) async fn start(
        binary: &Path,
        project: &Path,
        iso: &IsolatedEnv,
        initialization_timeout: Duration,
    ) -> Result<Self, String> {
        let mut command = Command::new(binary);
        iso.configure_command(&mut command);
        command.stderr(Stdio::null());
        let mut client = Self::spawn(command, project, true)?;
        client
            .initialize(
                "2025-03-26",
                "tokensave-bench",
                env!("CARGO_PKG_VERSION"),
                initialization_timeout,
            )
            .await?;
        Ok(client)
    }

    pub(crate) fn spawn(
        mut command: Command,
        project: &Path,
        timings: bool,
    ) -> Result<Self, String> {
        command
            .args(["serve", "--path"])
            .arg(project)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        if timings {
            command.arg("--timings");
        }
        let binary = command.get_program().to_string_lossy().into_owned();
        let mut child = tokio::process::Command::from(command)
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("spawn {binary} serve: {e}"))?;
        let input = child.stdin.take().ok_or("child stdin unavailable")?;
        let output = child.stdout.take().ok_or("child stdout unavailable")?;
        Ok(Self {
            child,
            input,
            output: BufReader::new(output),
            next_id: 1,
        })
    }

    pub(crate) async fn initialize(
        &mut self,
        protocol: &str,
        client: &str,
        version: &str,
        deadline: Duration,
    ) -> Result<(Instant, Value), String> {
        timeout(deadline, async {
            let response = self
                .request(
                    "initialize",
                    json!({
                        "protocolVersion": protocol,
                        "capabilities": {},
                        "clientInfo": {"name": client, "version": version}
                    }),
                )
                .await?;
            if let Some(error) = response_error(&response) {
                return Err(format!("initialize: {error}"));
            }
            let initialized = Instant::now();
            self.send(
                json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}}),
            )
            .await
            .map_err(|e| e.to_string())?;
            Ok((initialized, response))
        })
        .await
        .map_err(|_| "MCP initialization timed out".to_string())?
    }

    async fn send(&mut self, payload: Value) -> io::Result<()> {
        let mut data = payload.to_string();
        data.push('\n');
        self.input.write_all(data.as_bytes()).await?;
        self.input.flush().await
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await
            .map_err(|e| format!("write MCP request: {e}"))?;

        // Notifications and other frames can arrive before the call's reply.
        let mut line = Vec::new();
        loop {
            let size = self
                .output
                .read_until(b'\n', &mut line)
                .await
                .map_err(|e| format!("read MCP response: {e}"))?;
            if size == 0 {
                return Err("stdio server closed stdout unexpectedly".into());
            }
            if let Ok(value) = serde_json::from_slice::<Value>(&line) {
                if value["id"].as_u64() == Some(id) {
                    return Ok(value);
                }
            }
            line.clear();
        }
    }

    pub(crate) async fn call(&mut self, tool: &str, args: &Value) -> Result<Value, String> {
        self.request_with_timeout(
            "tools/call",
            json!({"name": tool, "arguments": args}),
            Duration::from_secs(120),
        )
        .await
    }

    pub(crate) async fn request_with_timeout(
        &mut self,
        method: &str,
        params: Value,
        deadline: Duration,
    ) -> Result<Value, String> {
        match timeout(deadline, self.request(method, params)).await {
            Ok(response) => response,
            Err(_) => {
                // A canceled write may have sent a partial JSON-RPC frame.
                // Close this session so later trials report a transport error.
                let _ = self.child.kill().await;
                Err(format!("{method}: MCP request timed out"))
            }
        }
    }

    pub(crate) async fn close(self) {
        let _ = self.shutdown(Duration::from_secs(3)).await;
    }

    pub(crate) fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    pub(crate) async fn shutdown(self, grace: Duration) -> Result<(), String> {
        let Self {
            mut child,
            input,
            output,
            ..
        } = self;
        drop(input);
        // Drain stdout while the server shuts down, including any final notification.
        let stopped = timeout(grace, async {
            let mut output = output;
            let mut sink = tokio::io::sink();
            tokio::try_join!(child.wait(), tokio::io::copy(&mut output, &mut sink))
        })
        .await;
        match stopped {
            Ok(Ok((status, _))) if status.success() => Ok(()),
            Ok(Ok((status, _))) => Err(format!("MCP server exited {status}")),
            Ok(Err(error)) => Err(format!("wait for MCP server: {error}")),
            Err(_) => {
                let _ = child.kill().await;
                Err("MCP server EOF shutdown timed out".into())
            }
        }
    }
}

pub(crate) fn response_error(response: &Value) -> Option<Value> {
    if let Some(error) = response.get("error") {
        return Some(error.clone());
    }
    match response.get("result") {
        Some(result) if result["isError"] == true => Some(result.clone()),
        Some(result) if result.is_object() => None,
        _ => Some(json!("MCP response has no result object")),
    }
}
