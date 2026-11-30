//! The process side: agy acp --stdio as a child, JSON-RPC over its pipes.
//! The frames and the update mapping are in agy; the tool server agy calls
//! back into is in agy_mcp.

use std::fs;
use std::io;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

use crate::agy::{self, Update as Frame};
use crate::{Error, Event, EventStream, Kind};

/// One agy process. Requests and replies share its pipes; one prompt runs at a time.
pub struct Session {
    child: Child,
    stdin: Mutex<ChildStdin>,
    lines: Mutex<Lines<BufReader<ChildStdout>>>,
    next_id: AtomicU64,
}

fn pipe(err: io::Error) -> Error {
    Error::new(Kind::Network, format!("agy pipe: {err}"))
}

impl Session {
    /// Starts agy with HOME set to home, so it reads the hook config staged there.
    pub async fn start(home: &Path) -> Result<Self, Error> {
        let mut child = Command::new("agy")
            .args(["acp", "--stdio"])
            .env("HOME", home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|err| Error::new(Kind::Other, format!("cannot start agy: {err}")))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| Error::new(Kind::Other, "agy has no stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| Error::new(Kind::Other, "agy has no stdout"))?;
        Ok(Self {
            child,
            stdin: Mutex::new(stdin),
            lines: Mutex::new(BufReader::new(stdout).lines()),
            next_id: AtomicU64::new(1),
        })
    }

    async fn send(&self, value: &Value) -> Result<(), Error> {
        let mut line = value.to_string();
        line.push('\n');
        let mut stdin = self.stdin.lock().await;
        stdin.write_all(line.as_bytes()).await.map_err(pipe)?;
        stdin.flush().await.map_err(pipe)
    }

    /// The next message from agy, or None once it has exited.
    async fn next(&self) -> Result<Option<Value>, Error> {
        let mut lines = self.lines.lock().await;
        match lines.next_line().await {
            Ok(Some(line)) => serde_json::from_str::<Value>(&line)
                .map(Some)
                .map_err(|err| Error::new(Kind::Other, format!("agy sent bad JSON: {err}"))),
            Ok(None) => Ok(None),
            Err(err) => Err(pipe(err)),
        }
    }

    /// The OS process id of agy, for the quota listener it owns.
    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    fn id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Answers a request from agy. Permission requests get the real decision;
    /// shroom offers no client methods, so anything else is refused.
    async fn refuse(&self, message: &Value) -> Result<(), Error> {
        let Some(id) = message.get("id") else {
            return Ok(());
        };
        let params = message.get("params").unwrap_or(&Value::Null);
        let reply = match message.get("method").and_then(Value::as_str) {
            Some("session/request_permission") => agy::permission_reply(id, params),
            _ => {
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "shroom offers no client methods"}})
            }
        };
        self.send(&reply).await
    }

    /// One request and its result. Notifications that arrive first are skipped.
    pub async fn call(&self, method: &str, params: Value) -> Result<Value, Error> {
        let id = self.id();
        self.send(&agy::request(id, method, params)).await?;
        loop {
            let Some(message) = self.next().await? else {
                return Err(Error::new(Kind::Network, "agy exited"));
            };
            if message.get("method").is_some() {
                self.refuse(&message).await?;
                continue;
            }
            if message.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(error) = message.get("error") {
                    let text = error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("agy error");
                    return Err(Error::new(Kind::Other, text));
                }
                return Ok(message.get("result").cloned().unwrap_or(Value::Null));
            }
        }
    }

    /// Initializes agy and opens a session in cwd whose only tools are the
    /// MCP server mcp (see agy::mcp_server). Returns the session id.
    /// Makes the session run model (agy's id, e.g. gemini-4-neon-high).
    pub async fn set_model(&self, session_id: &str, model: &str) -> Result<(), Error> {
        self.call(
            "session/set_model",
            json!({"sessionId": session_id, "modelId": model}),
        )
        .await
        .map(|_| ())
    }

    pub async fn open(&self, cwd: &Path, mcp: Value) -> Result<String, Error> {
        self.call(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {},
                "clientInfo": {"name": "shroom", "version": env!("CARGO_PKG_VERSION")},
            }),
        )
        .await?;
        let result = self
            .call(
                "session/new",
                json!({"cwd": cwd.to_string_lossy().into_owned(), "mcpServers": [mcp]}),
            )
            .await?;
        result
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| Error::new(Kind::Other, "agy gave no session id"))
    }

    /// Sends one session/prompt and yields shroom events as agy streams them.
    /// The last event is Done, with agy's usage and stop reason. Its message
    /// carries text only: agy ran its own tool calls before the prompt returned.
    pub fn prompt(self: Arc<Self>, session_id: String, text: String) -> EventStream {
        Box::pin(async_stream::stream! {
            let id = self.id();
            let params = json!({"sessionId": session_id, "prompt": [{"type": "text", "text": text}]});
            if let Err(err) = self.send(&agy::request(id, "session/prompt", params)).await {
                yield Err(err);
                return;
            }
            let mut assistant = String::new();
            let mut thinking = String::new();
            loop {
                let message = match self.next().await {
                    Ok(Some(message)) => message,
                    Ok(None) => {
                        yield Err(Error::new(Kind::Network, "agy exited during a turn"));
                        return;
                    }
                    Err(err) => {
                        yield Err(err);
                        return;
                    }
                };
                if message.get("method").and_then(Value::as_str) == Some("session/update") {
                    match agy::update(message.get("params").unwrap_or(&Value::Null)) {
                        Frame::Text(delta) => {
                            assistant.push_str(&delta);
                            yield Ok(Event::TextDelta { index: 0, delta });
                        }
                        Frame::Thinking(delta) => {
                            thinking.push_str(&delta);
                            yield Ok(Event::ThinkingDelta { index: 1, delta });
                        }
                        Frame::ToolCall { .. } | Frame::None => {}
                    }
                    continue;
                }
                if message.get("method").is_some() {
                    if let Err(err) = self.refuse(&message).await {
                        yield Err(err);
                        return;
                    }
                    continue;
                }
                if message.get("id").and_then(Value::as_u64) == Some(id) {
                    if let Some(error) = message.get("error") {
                        let text = error.get("message").and_then(Value::as_str).unwrap_or("agy error");
                        yield Err(Error::new(Kind::Other, text));
                        return;
                    }
                    let result = message.get("result").cloned().unwrap_or(Value::Null);
                    let reply = agy::assistant(&assistant, &thinking, Vec::new());
                    yield Ok(agy::done(reply, &result));
                    return;
                }
            }
        })
    }
}

/// Writes agy's hook config into home: the gate script, and the hook group
/// that runs it on every tool call.
pub fn stage_home(home: &Path) -> io::Result<()> {
    let config = home.join(".gemini").join("config");
    fs::create_dir_all(&config)?;
    let gate = config.join(agy::GATE_FILE);
    fs::write(&gate, agy::GATE_SCRIPT)?;
    fs::write(
        config.join("hooks.json"),
        agy::hooks(&gate.to_string_lossy()).to_string(),
    )
}
