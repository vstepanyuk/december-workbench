use std::fmt;
use std::pin::pin;
use std::process::Stdio;
use std::sync::Arc;

use anyhow::{Context as _, Result, bail, ensure};
use futures_util::future::{Either, select};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader,
};
use tokio::process::{ChildStdin, ChildStdout, Command};
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::runner::RunningChild;

const MAX_HEADER_BYTES: u64 = 8 * 1024;
const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
const JSON_RPC_VERSION: &str = "2.0";

/// A request-level JSON-RPC error; the transport itself can still be used.
#[derive(Debug, Deserialize)]
pub(super) struct ServerError {
    pub(super) code: i64,
    message: String,
}

impl fmt::Display for ServerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} ({})", self.message, self.code)
    }
}

impl std::error::Error for ServerError {}

/// One initialized stdio session. Drop the session if a transport operation is interrupted.
pub(super) struct Protocol {
    writer: Arc<Mutex<ChildStdin>>,
    _stop: oneshot::Sender<()>,
    responses: mpsc::Receiver<Value>,
    reader: JoinHandle<Result<()>>,
    next_id: i32,
}

impl Protocol {
    pub(super) async fn start(
        mut command: Command,
        root_uri: &str,
        settings: Value,
    ) -> Result<Self> {
        let folder_name = root_uri
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .filter(|name| !name.is_empty())
            .unwrap_or("workspace");
        let workspace_folders = json!([{ "uri": root_uri, "name": folder_name }]);
        let initialize = json!({
            "processId": std::process::id(),
            "rootUri": root_uri,
            "workspaceFolders": workspace_folders,
            "initializationOptions": settings,
            "capabilities": {
                "general": { "positionEncodings": ["utf-16"] },
                "textDocument": { "completion": { "contextSupport": true } },
                "workspace": { "configuration": true, "workspaceFolders": true }
            }
        });

        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = RunningChild::spawn(&mut command).context("starting language server")?;
        let stdin = child
            .child
            .stdin
            .take()
            .context("missing language server stdin")?;
        let stdout = child
            .child
            .stdout
            .take()
            .context("missing language server stdout")?;
        let writer = Arc::new(Mutex::new(stdin));
        let (send_response, responses) = mpsc::channel(1);
        let (stop, stopped) = oneshot::channel();
        let reader_writer = Arc::clone(&writer);
        let reader = tokio::spawn(async move {
            let result = match select(
                stopped,
                pin!(read_server(
                    stdout,
                    reader_writer,
                    send_response,
                    workspace_folders,
                    settings,
                )),
            )
            .await
            {
                Either::Left(_) => Ok(()),
                Either::Right((result, _)) => result,
            };
            // Stop subprocesses such as tsserver before reaping the group leader.
            #[cfg(unix)]
            if let Some(group) = child.group.take() {
                let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
            }
            let _ = child.child.start_kill();
            let status = child.wait().await.context("reaping language server");
            result.and(status.map(|_| ()))
        });
        let mut session = Self {
            writer,
            _stop: stop,
            responses,
            reader,
            next_id: 1,
        };
        let initialized = session.request("initialize", initialize).await?;
        if let Some(encoding) = initialized.pointer("/capabilities/positionEncoding") {
            ensure!(
                encoding.as_str() == Some("utf-16"),
                "language server must use UTF-16 positions"
            );
        }
        session.notify("initialized", json!({})).await?;
        Ok(session)
    }

    pub(super) async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id = id
            .checked_add(1)
            .context("language server request ID overflow")?;
        self.send_call(Some(id), method, params).await?;
        while let Some(response) = self.responses.recv().await {
            if response["id"].as_i64() != Some(i64::from(id)) {
                continue;
            }
            let Value::Object(mut response) = response else {
                bail!("invalid language server response to {method}");
            };
            if let Some(error) = response.remove("error") {
                let error: ServerError =
                    serde_json::from_value(error).context("malformed language server error")?;
                return Err(
                    anyhow::Error::new(error).context(format!("language server rejected {method}"))
                );
            }
            return response
                .remove("result")
                .context("language server response has no result");
        }
        (&mut self.reader)
            .await
            .context("joining language server reader")??;
        bail!("language server closed its response stream")
    }

    pub(super) async fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        self.send_call(None, method, params).await
    }

    async fn send_call(&mut self, id: Option<i32>, method: &str, params: Value) -> Result<()> {
        // Serialize large document notifications without copying their params into another Value.
        #[derive(Serialize)]
        struct Call<'a> {
            jsonrpc: &'static str,
            #[serde(skip_serializing_if = "Option::is_none")]
            id: Option<i32>,
            method: &'a str,
            params: Value,
        }
        write_frame(
            &self.writer,
            Call {
                jsonrpc: JSON_RPC_VERSION,
                id,
                method,
                params,
            },
        )
        .await
    }
}

async fn read_server(
    stdout: ChildStdout,
    writer: Arc<Mutex<ChildStdin>>,
    responses: mpsc::Sender<Value>,
    workspace_folders: Value,
    settings: Value,
) -> Result<()> {
    let mut reader = BufReader::new(stdout);
    loop {
        let message = read_frame(&mut reader).await?;
        if let Some(method) = message["method"].as_str() {
            if let Some(id) = message.get("id") {
                reply_to_request(
                    &writer,
                    method,
                    id,
                    &message["params"],
                    &workspace_folders,
                    &settings,
                )
                .await?;
            }
        } else if message.get("id").is_some() && responses.send(message).await.is_err() {
            return Ok(());
        }
    }
}

async fn reply_to_request(
    writer: &Mutex<ChildStdin>,
    method: &str,
    id: &Value,
    params: &Value,
    workspace_folders: &Value,
    settings: &Value,
) -> Result<()> {
    let (code, message) = match method {
        "workspace/configuration" => {
            if let Some(items) = params["items"].as_array() {
                let result: Vec<_> = items
                    .iter()
                    .map(|item| configuration(settings, item))
                    .collect();
                return write_result(writer, id, result).await;
            }
            (-32602, "Invalid params")
        }
        "workspace/workspaceFolders" => return write_result(writer, id, workspace_folders).await,
        _ => (-32601, "Method not found"),
    };
    write_frame(
        writer,
        json!({
            "jsonrpc": JSON_RPC_VERSION,
            "id": id,
            "error": { "code": code, "message": message }
        }),
    )
    .await
}

async fn write_result<T: Serialize>(
    writer: &Mutex<ChildStdin>,
    id: &Value,
    result: T,
) -> Result<()> {
    #[derive(Serialize)]
    struct Reply<'a, T> {
        jsonrpc: &'static str,
        id: &'a Value,
        result: T,
    }

    write_frame(
        writer,
        Reply {
            jsonrpc: JSON_RPC_VERSION,
            id,
            result,
        },
    )
    .await
}

fn configuration<'a>(settings: &'a Value, item: &Value) -> &'a Value {
    let Some(section) = item["section"].as_str().filter(|value| !value.is_empty()) else {
        return settings;
    };
    if let Some(value) = settings.get(section) {
        return value;
    }
    // These servers use flat initialization options but namespaced workspace settings.
    let (root, path) = section
        .split_once('.')
        .map_or((section, None), |(root, path)| (root, Some(path)));
    let root = match root {
        "deno" | "rust-analyzer" => settings.get(root).unwrap_or(settings),
        key => &settings[key],
    };
    path.map_or(root, |path| {
        path.split('.').fold(root, |value, key| &value[key])
    })
}

async fn write_frame(writer: &Mutex<ChildStdin>, message: impl Serialize) -> Result<()> {
    let body = serde_json::to_vec(&message).context("encoding language server message")?;
    drop(message);
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    let mut stdin = writer.lock().await;
    stdin
        .write_all(header.as_bytes())
        .await
        .context("writing language server header")?;
    stdin
        .write_all(&body)
        .await
        .context("writing language server message")?;
    Ok(())
}

async fn read_frame(reader: &mut (impl AsyncBufRead + Unpin)) -> Result<Value> {
    let length = {
        let mut headers = (&mut *reader).take(MAX_HEADER_BYTES);
        let mut line = Vec::new();
        let mut length = None;
        loop {
            line.clear();
            headers
                .read_until(b'\n', &mut line)
                .await
                .context("reading language server header")?;
            let line = line
                .strip_suffix(b"\r\n")
                .context("incomplete or oversized language server header")?;
            if line.is_empty() {
                break;
            }
            let line = std::str::from_utf8(line).context("invalid language server header")?;
            let (name, value) = line
                .split_once(':')
                .context("malformed language server header")?;
            if name.eq_ignore_ascii_case("Content-Length") {
                ensure!(
                    length.is_none(),
                    "duplicate language server Content-Length header"
                );
                let value = value.trim();
                ensure!(
                    value.bytes().all(|byte| byte.is_ascii_digit()),
                    "invalid language server Content-Length"
                );
                let size: usize = value
                    .parse()
                    .context("invalid language server Content-Length")?;
                ensure!(
                    (1..=MAX_MESSAGE_BYTES).contains(&size),
                    "language server message size out of bounds"
                );
                length = Some(size);
            }
        }
        length.context("missing language server Content-Length header")?
    };
    let mut body = vec![0; length];
    reader
        .read_exact(&mut body)
        .await
        .context("reading language server message")?;
    serde_json::from_slice(&body).context("decoding language server message")
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt as _;

    #[test]
    fn resolves_namespaced_configuration_without_resetting_nested_options() {
        let settings = json!({ "enable": true, "suggest": { "autoImports": true } });
        assert_eq!(
            configuration(&settings, &json!({ "section": "deno" })),
            &settings
        );
        assert_eq!(
            configuration(&settings, &json!({ "section": "deno.suggest.autoImports" })),
            &Value::Bool(true)
        );
        assert_eq!(
            configuration(&settings, &json!({ "section": "typescript" })),
            &Value::Null
        );
    }

    #[test]
    fn reads_consecutive_frames_with_extra_headers_and_utf8_bodies() {
        let frames = concat!(
            "Content-Type: application/vscode-jsonrpc; charset=utf-8\r\n",
            "content-length: 6\r\n\r\n\"🦀\"",
            "Content-Length: 4\r\n\r\nnull",
        );
        async {
            let mut reader = BufReader::new(frames.as_bytes());
            assert_eq!(read_frame(&mut reader).await.unwrap(), json!("🦀"));
            assert_eq!(read_frame(&mut reader).await.unwrap(), Value::Null);
        }
        .now_or_never()
        .expect("an in-memory frame should be ready immediately");
    }

    #[test]
    fn rejects_bad_lengths_and_truncated_frames() {
        let oversized_header = format!(
            "X-Extra: {}\r\nContent-Length: 4\r\n\r\nnull",
            "x".repeat(MAX_HEADER_BYTES as usize)
        );
        let oversized_message = format!("Content-Length: {}\r\n\r\n", MAX_MESSAGE_BYTES + 1);
        let cases = [
            "Content-Length: 1\r\nContent-Length: 4\r\n\r\nnull",
            "Content-Length: -1\r\n\r\nnull",
            "Content-Length: 5\r\n\r\nnull",
            "Content-Length: 4\r\nnull",
            "Content-Type: application/json\r\n\r\nnull",
            &oversized_header,
            &oversized_message,
        ];
        async {
            for frame in cases {
                let mut reader = BufReader::new(frame.as_bytes());
                assert!(
                    read_frame(&mut reader).await.is_err(),
                    "accepted {:?}",
                    &frame[..frame.len().min(64)]
                );
            }
        }
        .now_or_never()
        .expect("in-memory frames should be ready immediately");
    }
}
