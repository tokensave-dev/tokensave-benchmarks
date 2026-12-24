//! One MCP session that several tasks can use at the same time.

use std::collections::HashMap;
use std::process::ExitStatus;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::{oneshot, Mutex as AsyncMutex};
use tokio::task::JoinHandle;
use tokio::time::timeout;

use crate::process::ProcessGroup;

/// A reply with its size and the time at which it was read.
pub(crate) struct Reply {
    pub(crate) message: Value,
    pub(crate) bytes: usize,
    pub(crate) received: Instant,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

type Waiting = Arc<Mutex<HashMap<u64, oneshot::Sender<Reply>>>>;

/// Sends requests without waiting for earlier replies. A task reads the
/// replies and hands each one to its caller.
pub(crate) struct SharedMcp {
    group: ProcessGroup,
    child: Child,
    input: AsyncMutex<ChildStdin>,
    output: Mutex<Option<BufReader<ChildStdout>>>,
    reader: Mutex<Option<JoinHandle<()>>>,
    waiting: Waiting,
    next_id: AtomicU64,
}

impl SharedMcp {
    /// Takes over an initialized session. `next_id` must not have been used.
    /// Nothing is read until `start_reading`.
    pub(crate) fn new(
        group: ProcessGroup,
        child: Child,
        input: ChildStdin,
        output: BufReader<ChildStdout>,
        next_id: u64,
    ) -> Self {
        Self {
            group,
            child,
            input: AsyncMutex::new(input),
            output: Mutex::new(Some(output)),
            reader: Mutex::new(None),
            waiting: Waiting::default(),
            next_id: AtomicU64::new(next_id),
        }
    }

    pub(crate) fn start_reading(&self) {
        if let Some(output) = lock(&self.output).take() {
            let task = tokio::spawn(read_replies(output, Arc::clone(&self.waiting)));
            *lock(&self.reader) = Some(task);
        }
    }

    pub(crate) fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    /// Sends a tool call and returns the receiver of its reply.
    pub(crate) async fn send_call(
        &self,
        tool: &str,
        arguments: &Value,
    ) -> Result<oneshot::Receiver<Reply>, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = oneshot::channel();
        lock(&self.waiting).insert(id, sender);
        let mut line = json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": tool, "arguments": arguments}
        })
        .to_string();
        line.push('\n');
        let mut input = self.input.lock().await;
        input
            .write_all(line.as_bytes())
            .await
            .map_err(|error| format!("write MCP request: {error}"))?;
        input.flush().await.map_err(|error| error.to_string())?;
        Ok(receiver)
    }

    pub(crate) async fn call(
        &self,
        tool: &str,
        arguments: &Value,
        deadline: Duration,
    ) -> Result<Reply, String> {
        timeout(deadline, async {
            let reply = self.send_call(tool, arguments).await?;
            reply
                .await
                .map_err(|_| "the server closed its output".to_owned())
        })
        .await
        .map_err(|_| format!("{tool}: no reply within {} s", deadline.as_secs()))?
    }

    /// Closes the input and waits for a successful exit.
    pub(crate) async fn shutdown(self, grace: Duration) -> Result<(), String> {
        let Self {
            mut group,
            mut child,
            input,
            reader,
            ..
        } = self;
        drop(input);
        let reader = lock(&reader).take();
        let stopped = timeout(grace, async {
            let status: std::io::Result<ExitStatus> = child.wait().await;
            if let Some(reader) = reader {
                let _ = reader.await;
            }
            status
        })
        .await;
        match stopped {
            Ok(Ok(status)) if status.success() => Ok(()),
            Ok(Ok(status)) => Err(format!("MCP server exited {status}")),
            Ok(Err(error)) => Err(format!("wait for MCP server: {error}")),
            Err(_) => {
                group.kill();
                let _ = child.kill().await;
                Err("the MCP server did not stop in time".into())
            }
        }
    }
}

/// Ends when the server closes its output. Dropping the senders then tells
/// every caller that is still waiting.
async fn read_replies(mut output: BufReader<ChildStdout>, waiting: Waiting) {
    let mut line = Vec::new();
    while matches!(output.read_until(b'\n', &mut line).await, Ok(size) if size > 0) {
        let received = Instant::now();
        if let Ok(message) = serde_json::from_slice::<Value>(&line) {
            let sender = message["id"]
                .as_u64()
                .and_then(|id| lock(&waiting).remove(&id));
            if let Some(sender) = sender {
                let _ = sender.send(Reply {
                    message,
                    bytes: line.len(),
                    received,
                });
            }
        }
        line.clear();
    }
    lock(&waiting).clear();
}

#[cfg(all(test, unix))]
mod tests {
    use std::process::Command;

    use super::*;
    use crate::process;

    const DEADLINE: Duration = Duration::from_secs(10);

    fn server(script: &str) -> SharedMcp {
        let mut command = Command::new("sh");
        command
            .args(["-c", script])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped());
        let (mut child, group) = process::spawn(command).unwrap();
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        let server = SharedMcp::new(group, child, input, output, 1);
        server.start_reading();
        server
    }

    #[tokio::test]
    async fn replies_in_another_order_reach_their_callers() {
        let server = server(
            r#"read a; read b; echo '{"id":2,"result":"two"}'; echo '{"id":1,"result":"one"}'; cat"#,
        );
        let arguments = json!({});
        let (one, two) = tokio::join!(
            server.call("a", &arguments, DEADLINE),
            server.call("b", &arguments, DEADLINE)
        );
        assert_eq!(one.unwrap().message["result"], "one");
        assert_eq!(two.unwrap().message["result"], "two");
        server.shutdown(DEADLINE).await.unwrap();
    }

    #[tokio::test]
    async fn a_server_that_stops_fails_the_waiting_calls() {
        let server = server("read a; exit 3");
        let error = server.call("a", &json!({}), DEADLINE).await.err();
        assert_eq!(error.as_deref(), Some("the server closed its output"));
        assert!(server.shutdown(DEADLINE).await.is_err());
    }
}
