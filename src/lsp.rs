//! Minimal language-server client over stdio.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::time;

use crate::stdio_mcp::ProcessGroup;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_HEADER_BYTES: u64 = 8 * 1024;

pub(crate) struct LspClient {
    group: ProcessGroup,
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    next_id: u64,
}

impl LspClient {
    pub(crate) fn spawn(mut command: Command) -> Result<Self> {
        command.stdin(Stdio::piped()).stdout(Stdio::piped());
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let program = command.get_program().to_string_lossy().into_owned();
        let mut child = tokio::process::Command::from(command)
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| format!("spawn {program}: {error}"))?;
        let group = ProcessGroup::new(child.id());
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

    pub(crate) async fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}))
            .await
    }

    /// Returns the whole response, so callers can inspect error codes. The
    /// session cannot be used again after a timeout.
    pub(crate) async fn request(
        &mut self,
        method: &str,
        params: Value,
        deadline: Duration,
    ) -> Result<Value> {
        match time::timeout(deadline, self.exchange(method, params)).await {
            Ok(response) => response,
            Err(_) => {
                self.group.kill();
                Err(format!("language server timed out during {method}").into())
            }
        }
    }

    async fn exchange(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await?;
        loop {
            let message = self
                .receive()
                .await
                .map_err(|error| format!("during {method}: {error}"))?;
            if message["method"].is_string() {
                // The server numbers its own requests, so an ID alone does not
                // identify a response.
                if let Some(request) = message.get("id") {
                    let answer = server_request_answer(&message);
                    self.send(&json!({"jsonrpc": "2.0", "id": request, "result": answer}))
                        .await?;
                }
            } else if message["id"].as_u64() == Some(id) {
                return Ok(message);
            }
        }
    }

    async fn send(&mut self, message: &Value) -> Result<()> {
        let payload = message.to_string();
        let frame = format!("Content-Length: {}\r\n\r\n{payload}", payload.len());
        self.input.write_all(frame.as_bytes()).await?;
        self.input.flush().await?;
        Ok(())
    }

    async fn receive(&mut self) -> Result<Value> {
        let mut length = None;
        loop {
            let mut line = String::new();
            let size = (&mut self.output)
                .take(MAX_HEADER_BYTES)
                .read_line(&mut line)
                .await?;
            if size == 0 {
                return Err("language server closed stdout".into());
            }
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("content-length") {
                    length = Some(value.trim().parse::<usize>()?);
                }
            }
        }
        let length = length.ok_or("message has no Content-Length")?;
        if length > MAX_MESSAGE_BYTES {
            return Err("language server message exceeds 16 MiB".into());
        }
        let mut payload = vec![0; length];
        self.output.read_exact(&mut payload).await?;
        Ok(serde_json::from_slice(&payload)?)
    }

    pub(crate) async fn shutdown(mut self, grace: Duration) {
        if self.request("shutdown", Value::Null, grace).await.is_ok()
            && self.notify("exit", Value::Null).await.is_ok()
        {
            let _ = time::timeout(grace, self.child.wait()).await;
        }
        // Dropping the group kills anything the server left behind.
    }
}

fn server_request_answer(request: &Value) -> Value {
    match request["method"].as_str() {
        Some("workspace/configuration") => {
            let items = request["params"]["items"].as_array().map_or(0, Vec::len);
            json!(vec![Value::Null; items])
        }
        _ => Value::Null,
    }
}

pub(crate) fn path_to_uri(path: &Path) -> String {
    let mut uri = "file://".to_owned();
    for byte in path.to_string_lossy().bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            uri.push(char::from(byte));
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri
}

pub(crate) fn uri_to_path(uri: &str) -> Result<PathBuf> {
    let path = uri
        .strip_prefix("file://")
        .ok_or_else(|| format!("unsupported URI {uri}"))?;
    let mut bytes = Vec::new();
    let mut rest = path.as_bytes();
    while let Some((&byte, tail)) = rest.split_first() {
        if byte == b'%' {
            let digits = tail
                .get(..2)
                .ok_or_else(|| format!("truncated escape in {uri}"))?;
            bytes.push(u8::from_str_radix(std::str::from_utf8(digits)?, 16)?);
            rest = &tail[2..];
        } else {
            bytes.push(byte);
            rest = tail;
        }
    }
    Ok(String::from_utf8(bytes)?.into())
}

/// Converts a UTF-16 LSP column to a one-based UTF-8 byte column.
pub(crate) fn lsp_column_to_byte(line: &str, utf16_column: usize) -> usize {
    let mut units = 0;
    for (offset, character) in line.char_indices() {
        units += character.len_utf16();
        if units > utf16_column {
            return offset + 1;
        }
    }
    line.len() + 1
}

/// Converts a one-based UTF-8 byte column to a UTF-16 LSP column.
pub(crate) fn byte_column_to_lsp(line: &str, column: usize) -> Option<usize> {
    let prefix = line.get(..column.checked_sub(1)?)?;
    Some(prefix.encode_utf16().count())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns_convert_between_utf16_and_bytes() {
        let line = "é😀 target";
        assert_eq!(line.find("target"), Some(7));
        assert_eq!(lsp_column_to_byte(line, 4), 8);
        assert_eq!(byte_column_to_lsp(line, 8), Some(4));
        assert_eq!(lsp_column_to_byte(line, 99), line.len() + 1);
        assert_eq!(
            byte_column_to_lsp(line, 2),
            None,
            "column inside a character"
        );
        assert_eq!(byte_column_to_lsp(line, 0), None);
    }

    #[test]
    fn uris_round_trip_escaped_paths() -> Result<()> {
        let path = Path::new("/tmp/a b/é#.rs");
        let uri = path_to_uri(path);
        assert_eq!(uri, "file:///tmp/a%20b/%C3%A9%23.rs");
        assert_eq!(uri_to_path(&uri)?, path);
        assert!(uri_to_path("untitled:1").is_err());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_server_request_with_a_matching_id_is_not_the_response() -> Result<()> {
        let frame = |body: &str| format!("Content-Length: {}\\r\\n\\r\\n{}", body.len(), body);
        let request =
            frame(r#"{"id":1,"method":"workspace/configuration","params":{"items":[{}]}}"#);
        let response = frame(r#"{"id":1,"result":"real"}"#);
        let mut command = Command::new("sh");
        command.args([
            "-c",
            &format!("printf '{request}{response}'; cat >/dev/null"),
        ]);
        let mut client = LspClient::spawn(command)?;
        let answer = client
            .request("initialize", json!({}), Duration::from_secs(10))
            .await?;
        assert_eq!(answer["result"], "real");
        Ok(())
    }
}
