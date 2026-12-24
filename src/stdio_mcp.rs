use std::io;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::time::timeout;

use crate::isolation::IsolatedEnv;
use crate::process::{self, ProcessGroup};
use crate::shared_mcp::SharedMcp;

/// Longest accepted response line. A server that never ends a line would
/// otherwise fill the runner's memory until the deadline.
const MAX_RESPONSE_BYTES: u64 = 16 * 1024 * 1024;

/// One external stdio MCP server.
///
/// The server leads its own process group, which is killed when the session ends,
/// so its descendants cannot outlive it.
pub(crate) struct StdioMcp {
    group: ProcessGroup,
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
        command.args(["serve", "--path"]).arg(project);
        if timings {
            command.arg("--timings");
        }
        Self::spawn_server(command)
    }

    /// Starts a server whose command line is already complete.
    pub(crate) fn spawn_server(mut command: Command) -> Result<Self, String> {
        command.stdin(Stdio::piped()).stdout(Stdio::piped());
        let (mut child, group) = process::spawn(command)?;
        let input = child.stdin.take().ok_or("child stdin unavailable")?;
        let output = child.stdout.take().ok_or("child stdout unavailable")?;
        Ok(Self {
            group,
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
            let size = (&mut self.output)
                .take(MAX_RESPONSE_BYTES)
                .read_until(b'\n', &mut line)
                .await
                .map_err(|e| format!("read MCP response: {e}"))?;
            if size as u64 == MAX_RESPONSE_BYTES && !line.ends_with(b"\n") {
                self.group.kill();
                return Err("MCP response exceeds 16 MiB".into());
            }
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
                self.group.kill();
                let _ = self.child.kill().await;
                Err(format!("{method}: MCP request timed out"))
            }
        }
    }

    /// Lets several tasks use this session at the same time.
    pub(crate) fn into_shared(self) -> SharedMcp {
        SharedMcp::new(
            self.group,
            self.child,
            self.input,
            self.output,
            self.next_id,
        )
    }

    pub(crate) async fn close(self) {
        let _ = self.shutdown(Duration::from_secs(3)).await;
    }

    pub(crate) fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    /// Closes stdin, waits for a successful exit and kills any descendants.
    pub(crate) async fn shutdown(self, grace: Duration) -> Result<(), String> {
        self.stop(grace).await.0
    }

    /// Like `shutdown`, but descendants keep running until the returned guard is
    /// dropped, so the caller can check which ones survived.
    pub(crate) async fn stop(self, grace: Duration) -> (Result<(), String>, ProcessGroup) {
        let Self {
            mut group,
            mut child,
            input,
            mut output,
            ..
        } = self;
        drop(input);
        // Drain stdout while the server shuts down, including any final notification.
        let mut sink = tokio::io::sink();
        let stopped = timeout(grace, async {
            tokio::try_join!(child.wait(), tokio::io::copy(&mut output, &mut sink))
        })
        .await;
        let result = match stopped {
            Ok(Ok((status, _))) if status.success() => Ok(()),
            Ok(Ok((status, _))) => Err(format!("MCP server exited {status}")),
            Ok(Err(error)) => Err(format!("wait for MCP server: {error}")),
            Err(_) => {
                group.kill();
                let _ = child.kill().await;
                Err("MCP server EOF shutdown timed out".into())
            }
        };
        (result, group)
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::process::tests::{assert_group_exits, group_is_alive};

    const SHORT: Duration = Duration::from_millis(200);
    const LONG: Duration = Duration::from_secs(10);
    const HANDSHAKE: &str = r#"read l; echo '{"jsonrpc":"2.0","id":1,"result":{}}'; read l; "#;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    /// Starts a real child that runs `script` and returns its process group.
    fn server(iso: &IsolatedEnv, script: &str) -> Result<(StdioMcp, i32), String> {
        let mut command = Command::new("sh");
        iso.configure_command(&mut command);
        command.args(["-c", script]).stderr(Stdio::null());
        let client = StdioMcp::spawn_server(command)?;
        let group = client
            .pid()
            .and_then(|pid| i32::try_from(pid).ok())
            .ok_or("missing pid")?;
        Ok((client, group))
    }

    async fn initialize(client: &mut StdioMcp, deadline: Duration) -> Result<(), String> {
        client
            .initialize("2025-03-26", "test", "1", deadline)
            .await
            .map(drop)
    }

    #[tokio::test]
    async fn clean_sessions_exit_and_overlapping_servers_are_independent() -> TestResult {
        let iso = IsolatedEnv::new("balanced")?;
        let script = format!("{HANDSHAKE} cat >/dev/null");
        let (mut first, first_group) = server(&iso, &script)?;
        let (mut second, second_group) = server(&iso, &script)?;
        initialize(&mut first, LONG).await?;
        initialize(&mut second, LONG).await?;
        second.shutdown(LONG).await?;
        assert_group_exits(second_group).await;
        assert!(
            first.child.try_wait()?.is_none(),
            "closing one server stopped the other"
        );
        first.shutdown(LONG).await?;
        assert_group_exits(first_group).await;
        Ok(())
    }

    #[tokio::test]
    async fn stalled_initialization_times_out() -> TestResult {
        let iso = IsolatedEnv::new("balanced")?;
        for script in ["sleep 60", "printf partial; sleep 60"] {
            let (mut client, group) = server(&iso, script)?;
            let error = initialize(&mut client, SHORT).await.err();
            assert_eq!(error.as_deref(), Some("MCP initialization timed out"));
            drop(client);
            assert_group_exits(group).await;
        }
        Ok(())
    }

    #[tokio::test]
    async fn closed_stdout_is_an_error() -> TestResult {
        let iso = IsolatedEnv::new("balanced")?;
        let (mut client, group) = server(&iso, "read l; exec 1>&-; cat >/dev/null")?;
        let error = initialize(&mut client, LONG).await.err();
        assert_eq!(
            error.as_deref(),
            Some("stdio server closed stdout unexpectedly")
        );
        drop(client);
        assert_group_exits(group).await;
        Ok(())
    }

    #[tokio::test]
    async fn stalled_reads_and_writes_time_out() -> TestResult {
        let iso = IsolatedEnv::new("balanced")?;
        for (rest, size) in [("cat >/dev/null", 1), ("sleep 60", 1 << 20)] {
            let (mut client, group) = server(&iso, &format!("{HANDSHAKE} {rest}"))?;
            initialize(&mut client, LONG).await?;
            let params = json!({"data": "x".repeat(size)});
            let error = client
                .request_with_timeout("ping", params, SHORT)
                .await
                .err();
            assert_eq!(error.as_deref(), Some("ping: MCP request timed out"));
            assert_group_exits(group).await;
        }
        Ok(())
    }

    #[tokio::test]
    async fn other_frames_before_the_response_are_skipped() -> TestResult {
        let iso = IsolatedEnv::new("balanced")?;
        let frames = r#"read l; echo '[]'; echo 'not json'; echo '{"method":"notice"}'; echo '{"id":2,"result":{"text":"café"}}'; cat >/dev/null"#;
        let (mut client, _) = server(&iso, &format!("{HANDSHAKE} {frames}"))?;
        initialize(&mut client, LONG).await?;
        let response = client.request_with_timeout("ping", json!({}), LONG).await?;
        assert_eq!(response["result"]["text"], "café");
        client.shutdown(LONG).await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_descendant_holding_stdout_is_killed() -> TestResult {
        let iso = IsolatedEnv::new("balanced")?;
        let (mut client, group) = server(&iso, &format!("{HANDSHAKE} sleep 60 & exit 0"))?;
        // The backgrounded list never answers, and the leader exits at once.
        let _ = initialize(&mut client, SHORT).await;
        let error = client.shutdown(SHORT).await.err();
        assert_eq!(error.as_deref(), Some("MCP server EOF shutdown timed out"));
        assert_group_exits(group).await;
        Ok(())
    }

    #[tokio::test]
    async fn workers_that_survive_a_clean_exit_are_killed() -> TestResult {
        let iso = IsolatedEnv::new("balanced")?;
        // The worker does not hold stdout, so the server's exit looks clean.
        let script = r#"sleep 60 </dev/null >/dev/null & read l; echo '{"id":1,"result":{}}'; cat >/dev/null"#;
        let (mut client, group) = server(&iso, script)?;
        initialize(&mut client, LONG).await?;
        client.shutdown(LONG).await?;
        assert_group_exits(group).await;

        let (mut client, group) = server(&iso, script)?;
        initialize(&mut client, LONG).await?;
        let (stopped, guard) = client.stop(LONG).await;
        stopped?;
        assert!(
            group_is_alive(group),
            "the caller cannot inspect the worker"
        );
        drop(guard);
        assert_group_exits(group).await;
        Ok(())
    }

    #[tokio::test]
    async fn an_unterminated_response_is_capped() -> TestResult {
        let iso = IsolatedEnv::new("balanced")?;
        let script = "read l; head -c 17825792 /dev/zero; sleep 60";
        let (mut client, group) = server(&iso, script)?;
        let error = initialize(&mut client, LONG).await.err();
        assert_eq!(error.as_deref(), Some("MCP response exceeds 16 MiB"));
        drop(client);
        assert_group_exits(group).await;
        Ok(())
    }

    #[tokio::test]
    async fn a_missing_binary_is_a_spawn_error() {
        let error = StdioMcp::spawn_server(Command::new("/nonexistent/server")).err();
        assert!(error.is_some_and(|error| error.starts_with("spawn /nonexistent/server")));
    }
}
