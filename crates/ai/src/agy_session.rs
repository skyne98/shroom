//! The process side: agy acp --stdio as a child, JSON-RPC over its pipes.
//! The frames and the update mapping are in agy; the tool server agy calls
//! back into is in agy_mcp.
//!
//! One prompt runs at a time. A prompt whose stream is dropped before it
//! ends (the user stopped the turn) is wound down: agy gets session/cancel,
//! and its late updates and reply are read off before the next request, so
//! they never leak into the next turn. agy that does not wind down in time
//! is killed and the session reports itself broken.

use std::collections::VecDeque;
use std::fs;
use std::io;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{Mutex, OwnedMutexGuard};

use crate::agy::{self, Update as Frame};
use crate::{Error, Event, EventStream, Kind};

/// How long a stopped turn gets to wind down before agy is killed.
const STOP_WAIT: Duration = Duration::from_secs(20);
/// Lines of agy's stderr kept for error messages.
const STDERR_LINES: usize = 8;

/// One agy process. Requests and replies share its pipes; one prompt runs at a time.
pub struct Session {
    child: std::sync::Mutex<Child>,
    pid: Option<u32>,
    stdin: Mutex<ChildStdin>,
    lines: Mutex<Lines<BufReader<ChildStdout>>>,
    next_id: AtomicU64,
    /// Held by the running request, and by a stopped prompt until agy has
    /// wound it down.
    turn: Arc<Mutex<()>>,
    /// A stopped prompt did not wind down: agy was killed.
    broken: AtomicBool,
    /// The last lines agy wrote to stderr.
    stderr: Arc<std::sync::Mutex<VecDeque<String>>>,
}

fn pipe(err: io::Error) -> Error {
    Error::new(Kind::Network, format!("agy pipe: {err}"))
}

impl Session {
    /// Starts agy with HOME set to home, so it reads the hook config staged there.
    pub async fn start(home: &Path) -> Result<Self, Error> {
        let mut command = Command::new("agy");
        command
            .args(["acp", "--stdio"])
            .env("HOME", home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // It talks over the pipes, and must not also ask our terminal.
        crate::detach::detach(command.as_std_mut());
        let mut child = command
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
        let stderr = Arc::new(std::sync::Mutex::new(VecDeque::new()));
        if let Some(pipe) = child.stderr.take() {
            let kept = stderr.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(pipe).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if line.trim().is_empty() {
                        continue;
                    }
                    let Ok(mut kept) = kept.lock() else {
                        return;
                    };
                    if kept.len() == STDERR_LINES {
                        kept.pop_front();
                    }
                    kept.push_back(line.chars().take(300).collect());
                }
            });
        }
        Ok(Self {
            pid: child.id(),
            child: std::sync::Mutex::new(child),
            stdin: Mutex::new(stdin),
            lines: Mutex::new(BufReader::new(stdout).lines()),
            next_id: AtomicU64::new(1),
            turn: Arc::new(Mutex::new(())),
            broken: AtomicBool::new(false),
            stderr,
        })
    }

    /// The error for agy gone or unusable, with the last of its stderr.
    fn gone(&self, what: &str) -> Error {
        let said = self
            .stderr
            .lock()
            .map(|lines| lines.iter().cloned().collect::<Vec<_>>().join("\n"))
            .unwrap_or_default();
        let message = if said.is_empty() {
            what.to_string()
        } else {
            format!("{what}; agy said:\n{said}")
        };
        Error::new(Kind::Network, message)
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
        self.pid
    }

    fn id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Answers a request from agy. Permission requests get the real decision
    /// (or cancelled, while a stopped turn winds down); shroom offers no
    /// client methods, so anything else is refused. Notifications need no answer.
    async fn answer(&self, message: &Value, stopping: bool) -> Result<(), Error> {
        let Some(id) = message.get("id") else {
            return Ok(());
        };
        let params = message.get("params").unwrap_or(&Value::Null);
        let reply = match message.get("method").and_then(Value::as_str) {
            Some("session/request_permission") if stopping => {
                agy::reply(id, json!({"outcome": {"outcome": "cancelled"}}))
            }
            Some("session/request_permission") => agy::permission_reply(id, params),
            _ => {
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "shroom offers no client methods"}})
            }
        };
        self.send(&reply).await
    }

    /// One request and its result. Notifications that arrive first are skipped.
    pub async fn call(&self, method: &str, params: Value) -> Result<Value, Error> {
        let _turn = self.turn.lock().await;
        if self.broken.load(Ordering::SeqCst) {
            return Err(self.gone("agy did not stop its last turn"));
        }
        let id = self.id();
        self.send(&agy::request(id, method, params)).await?;
        loop {
            let Some(message) = self.next().await? else {
                return Err(self.gone("agy exited"));
            };
            if message.get("method").is_some() {
                self.answer(&message, false).await?;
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

    /// Makes the session run model (agy's id, e.g. gemini-4-neon-high).
    pub async fn set_model(&self, session_id: &str, model: &str) -> Result<(), Error> {
        self.call(
            "session/set_model",
            json!({"sessionId": session_id, "modelId": model}),
        )
        .await
        .map(|_| ())
    }

    /// Initializes the ACP connection.
    async fn initialize(&self) -> Result<(), Error> {
        self.call(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {},
                "clientInfo": {"name": "shroom", "version": env!("CARGO_PKG_VERSION")},
            }),
        )
        .await
        .map(|_| ())
    }

    /// Initializes agy and opens a session in cwd whose only tools are the
    /// MCP server mcp (see agy::mcp_server). Returns the session id.
    pub async fn open(&self, cwd: &Path, mcp: Value) -> Result<String, Error> {
        self.initialize().await?;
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

    /// Initializes agy and resumes an existing session in cwd with the current
    /// MCP server attached, keeping its conversation DB and prompt cache.
    pub async fn resume(&self, cwd: &Path, session_id: &str, mcp: Value) -> Result<String, Error> {
        self.initialize().await?;
        let result = self
            .call(
                "session/resume",
                json!({
                    "sessionId": session_id,
                    "cwd": cwd.to_string_lossy().into_owned(),
                    "mcpServers": [mcp],
                }),
            )
            .await?;
        Ok(result
            .get("sessionId")
            .and_then(Value::as_str)
            .unwrap_or(session_id)
            .to_string())
    }

    /// Kills and reaps agy synchronously (used before exec-restarting shroom
    /// so no defunct zombie child survives the exec).
    pub(crate) fn kill_and_reap(&self) {
        self.broken.store(true, Ordering::SeqCst);
        if let Ok(mut child) = self.child.lock() {
            let _ = child.start_kill();
            for _ in 0..50 {
                if child.try_wait().ok().flatten().is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    /// Sends one session/prompt with these content blocks and yields shroom
    /// events as agy streams them. The last event is Done, with agy's usage
    /// and stop reason. Its message carries text only: agy ran its own tool
    /// calls before the prompt returned. Dropping the stream early stops the
    /// prompt (see [`Session`]).
    pub fn prompt(self: Arc<Self>, session_id: String, blocks: Vec<Value>) -> EventStream {
        Box::pin(async_stream::stream! {
            let guard = self.turn.clone().lock_owned().await;
            if self.broken.load(Ordering::SeqCst) {
                yield Err(self.gone("agy did not stop its last turn"));
                return;
            }
            let id = self.id();
            let mut turn = Turn {
                session: self.clone(),
                session_id: session_id.clone(),
                id,
                guard: Some(guard),
            };
            let params = json!({"sessionId": session_id, "prompt": blocks});
            if let Err(err) = self.send(&agy::request(id, "session/prompt", params)).await {
                turn.finish();
                yield Err(err);
                return;
            }
            let mut assistant = String::new();
            let mut thinking = String::new();
            loop {
                let message = match self.next().await {
                    Ok(Some(message)) => message,
                    Ok(None) => {
                        turn.finish();
                        yield Err(self.gone("agy exited during a turn"));
                        return;
                    }
                    Err(err) => {
                        turn.finish();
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
                        // shroom's own tool calls show up as program rows
                        // from the tool server's side; agy's built-in tools
                        // are refused by the hook before they run. Still
                        // yield ToolCallStart so the caller's idle timer sees
                        // activity when the model emits no text/thinking
                        // between tool calls.
                        Frame::ToolCall { .. } => {
                            yield Ok(Event::ToolCallStart { index: 0 });
                        }
                        Frame::None => {}
                    }
                    continue;
                }
                if message.get("method").is_some() {
                    if let Err(err) = self.answer(&message, false).await {
                        turn.finish();
                        yield Err(err);
                        return;
                    }
                    continue;
                }
                if message.get("id").and_then(Value::as_u64) == Some(id) {
                    // Finished before the last yield: a caller that stops
                    // reading at Done must not cancel a turn that ended.
                    turn.finish();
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

    /// Stops the prompt id: session/cancel, then everything agy still sends
    /// for it is read off (questions answered "cancelled") until its reply.
    /// agy that does not get there in time is killed.
    async fn wind_down(&self, session_id: &str, id: u64) {
        let cancel = agy::notification("session/cancel", json!({"sessionId": session_id}));
        let wound = async {
            self.send(&cancel).await.ok()?;
            loop {
                let message = self.next().await.ok()??;
                if message.get("method").is_some() {
                    self.answer(&message, true).await.ok()?;
                    continue;
                }
                if message.get("id").and_then(Value::as_u64) == Some(id) {
                    return Some(());
                }
            }
        };
        if !matches!(tokio::time::timeout(STOP_WAIT, wound).await, Ok(Some(()))) {
            self.give_up();
        }
    }

    /// Marks the session broken and kills agy: its next request fails, and
    /// the lane that owns it opens a fresh one.
    fn give_up(&self) {
        self.broken.store(true, Ordering::SeqCst);
        if let Ok(mut child) = self.child.lock() {
            let _ = child.start_kill();
        }
    }
}

/// The running prompt. Dropped before [`Turn::finish`] (its stream was
/// dropped), it winds the prompt down in the background and holds the
/// session's turn until then.
struct Turn {
    session: Arc<Session>,
    session_id: String,
    id: u64,
    guard: Option<OwnedMutexGuard<()>>,
}

impl Turn {
    /// agy answered the prompt: nothing to wind down.
    fn finish(&mut self) {
        self.guard = None;
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        let Some(guard) = self.guard.take() else {
            return;
        };
        let session = self.session.clone();
        let (session_id, id) = (std::mem::take(&mut self.session_id), self.id);
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                // A task dropped before it wound the prompt down (its runtime
                // shut down) leaves agy mid-turn: give up on the session then.
                let pending = Pending(Some(session.clone()));
                handle.spawn(async move {
                    session.wind_down(&session_id, id).await;
                    pending.disarm();
                    drop(guard);
                });
            }
            Err(_) => session.give_up(),
        }
    }
}

/// Gives up on its session when dropped while still set.
struct Pending(Option<Arc<Session>>);

impl Pending {
    /// The prompt was wound down: nothing to give up.
    fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if let Some(session) = self.0.take() {
            session.give_up();
        }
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
