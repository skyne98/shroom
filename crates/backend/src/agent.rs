//! Agent loop: stream a turn, run the model's code, repeat until it answers.
//!
//! Tools are code (see [`shroom_js`]): the model gets ONE tool, `js`, whose
//! argument is a JavaScript program where read/write/edit/ls/sh are async
//! functions. One model turn can then read five files in parallel, patch two,
//! run the tests and return only the failures, instead of the five-to-ten
//! round trips a one-action-per-call agent needs (Tura's measured win).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{Value, json};
use shroom_ai::agy_mcp::ToolResult;
use shroom_ai::{
    Content, Context, Cost, Effort, Error, Event, Kind, Message, Model, Role, StopReason, Tool,
    Usage,
};
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

use crate::compact::{self, Compactor, Summarizer};
use crate::provider::Provider;

/// Program output kept in the conversation; anything longer is saved to a
/// file and the model gets its head, tail and the path. Output is never
/// changed after it is sent: rewriting history breaks the prompt cache, and a
/// cached token costs a fiftieth of a fresh one.
const RESULT_CHARS: usize = 6_000;

/// The current local time as one line: weekday, date, time to the
/// second, zone abbreviation and UTC offset.
pub(crate) fn now_line() -> String {
    let now = chrono::Local::now();
    // %Z is the zone abbreviation where the platform knows one (CET);
    // where it does not it repeats the offset, which (UTC…) already says.
    let zone = now.format("%Z").to_string();
    let named = zone.chars().any(|c| c.is_alphabetic());
    format!(
        "{}{}{} (UTC{})]",
        shroom_ai::CURRENT_TIME_PREFIX,
        now.format("%A, %Y-%m-%d %H:%M:%S"),
        if named {
            format!(" {zone}")
        } else {
            String::new()
        },
        now.format("%z"),
    )
}

/// Append the current time to a conversation on its way out: into the
/// last message (no new turn, no broken alternation), or, when the last
/// message is a tool result, as its own user turn after it. The result
/// is only ever applied to a clone about to be sent, never to the
/// stored history, so nothing already cached is rewritten. The stamp
/// must ride at the tail, past the cached history: the system prompt
/// is the first message on the wire, so a fresh timestamp there
/// diverges before the history and busts the prompt cache every turn
/// (on DeepSeek a cached token costs a fiftieth of a fresh one).
pub(crate) fn stamp(messages: &mut Vec<Message>) {
    let line = now_line();
    match messages.last_mut() {
        Some(last) if last.role == Role::Tool => messages.push(Message::user(line)),
        Some(last) => last.content.push(Content::Text { text: line }),
        None => messages.push(Message::user(line)),
    }
}

/// Tries per model call for transient failures (rate limit, overload, network).
const MAX_ATTEMPTS: u32 = 6;
/// Tries when the model answers with nothing at all.
const EMPTY_ATTEMPTS: u32 = 3;
/// Compact-and-retry rounds after context overflow errors in one call; each
/// one lowers the learned limit and compacts harder, the last trims.
const OVERFLOW_ATTEMPTS: u8 = 4;
/// Tries when the provider goes silent: the wait grows each try, so four
/// tries reach a first byte that takes many minutes.
pub(crate) const STALL_ATTEMPTS: u32 = 4;
/// No meaningful data from the provider for this long = stalled (reasoning
/// models stream their thinking, so silence this long is not normal).
const IDLE: Duration = Duration::from_secs(120);
/// A local sub (agy) thinks server-side before its first byte and can stay
/// silent far longer; retrying into the same short wall never succeeds.
const IDLE_AGY: Duration = Duration::from_secs(600);
/// Cap on the wait once it has grown after repeated stalls.
const IDLE_MAX: Duration = Duration::from_secs(1800);
/// Total quiet tolerated while shroom runs a tool call for the provider
/// (agy MCP calls): past this the tool is stuck, not slow, and the turn
/// stalls like any other silence instead of waiting forever.
const PAUSE_MAX: Duration = Duration::from_secs(600);

/// The stall wait for one attempt: the base wait grown x2.5 per stall, so a
/// slow first byte is waited out rather than restarted into the same wall.
/// `SHROOM_IDLE_SECS` replaces the base (fault tests).
pub(crate) fn stall_wait(model: &Model, stalls: u32) -> Duration {
    let base = std::env::var("SHROOM_IDLE_SECS")
        .ok()
        .and_then(|secs| secs.parse().ok())
        .map_or_else(
            || if model.is_agy() { IDLE_AGY } else { IDLE },
            Duration::from_secs,
        );
    let mut wait = base;
    for _ in 0..stalls {
        wait = wait.mul_f64(2.5).min(IDLE_MAX);
    }
    wait
}

/// Whether an event is real progress, ending the silence. Empty deltas are
/// not: a queueing provider can drip them for hours without answering, and
/// each one used to restart the stall wait.
pub(crate) fn meaningful(event: &Event) -> bool {
    match event {
        Event::ThinkingDelta { delta, .. } | Event::TextDelta { delta, .. } => !delta.is_empty(),
        Event::ToolCallDelta { delta, .. } => !delta.is_empty(),
        _ => true,
    }
}

pub const SYSTEM: &str = "You are a coding assistant working in the user's project directory.
Answer directly; use code only when the task needs the filesystem or a shell.

You have one tool, `js`: you write the body of an async JavaScript function and it runs at once.
Inside it these async functions exist (paths relative to the session's working directory):
{TOOLS}
Plain JS only: no require/import/fetch/process. Use sh for anything else.
`cd` is a session-level move, not a shell. Use it only when the work itself belongs in another directory: the
project migrates to another checkout, or the session's focus moves to another repo. It moves the session there for
everything after it (the rest of this program, every later run, and the session's own files), so it is not how to
reach another directory for one call: read, write and edit take whatever path they need, and sh({cmd}, {cwd}) runs
one command elsewhere. Inside one shell line, cd in the command is just the shell.

Make every call count. One program should do all work whose inputs you already know:
- independent reads/searches together: await Promise.all([read(a), read(b), sh('rg -n foo src')])
- dependent work in order with await; a thrown error stops the program
- edit, then verify in the same program: const t = await sh('cargo test -q', {timeout: 55000}); if (t.code) return t.out
- return or console.log only what you need to see next, not whole files you won't use
- keep commands fast: never scan whole disks or home directories (du/find over ~ or /);
  bound them (du -sh -d1 dir, find dir -maxdepth 2) and pass {timeout} for anything slow
Give every program a title: 2 to 6 words saying what it does, like a commit subject ('Find the auth middleware', 'Run the failing tests'). The user sees the title, not the code.

Big tasks: research only until you can name the files and functions to change, then write. Read with a question in mind, and don't read the same thing twice.
Once you have a plan for work spanning several files, put it where it survives: a short design note in the project or the task list. Long sessions get compacted and your reasoning doesn't carry over; what is on disk does.
Build a small working slice first and extend it, rather than designing everything up front. If you notice yourself re-reading or re-planning, start writing code.";

/// Everything the UI shows while a run is in flight.
#[derive(Clone, Debug, PartialEq)]
pub enum Update {
    /// A model call starts; output after this belongs to it (dropped on retry).
    Attempt,
    Thinking(String),
    Text(String),
    /// The model is still writing a `js` program: its title once the first
    /// line is in, and how many lines so far.
    Drafting {
        title: Option<String>,
        lines: usize,
    },
    /// A `js` program starts.
    Program {
        title: String,
    },
    /// One tool call inside the running program finished.
    Call(shroom_js::Call),
    /// The call still running printed more: its output tail so far,
    /// replacing the last. Progress only, never transcript.
    CallProgress(String),
    /// A program `cd`ed: the run works in this directory from now on, and
    /// so does the session (the app moves it to that directory's project).
    Cwd(PathBuf),
    /// The program finished.
    ProgramDone {
        calls: usize,
        secs: f64,
        error: Option<String>,
    },
    /// A model call failed transiently; the same call repeats after `secs`.
    Retry {
        attempt: u32,
        max: u32,
        secs: f64,
        reason: String,
    },
    /// A model turn ended; usage so far.
    Usage(Usage),
    /// The history is being compacted (the next call waits for it).
    Compacting,
    /// A queued message (see [`Inbox`]) joined the conversation as a user turn.
    Steered(String),
    /// A note about a background job (it ended, or waits for input) joined
    /// the conversation as a user message.
    Job(String),
    /// Images the programs read: the model sees them next, the user now.
    Shown(Vec<shroom_ai::Image>),
    /// The model ran this many programs in a row without changing a file,
    /// and was reminded to write.
    Nudge(usize),
    /// Old tool results were dropped to save context: `calls` of them, about
    /// `freed` tokens.
    Shed {
        calls: usize,
        freed: u64,
    },
    /// The history was compacted from about `before` to `after` tokens.
    Compacted {
        before: u64,
        after: u64,
        /// Summarizer that wrote the summary (`digest`/`trim` = no model).
        by: String,
    },
    /// The conversation so far, after a round of tool calls: valid to send
    /// as it is (every call answered). Saved, so a crash or a power cut in
    /// the middle of a long run keeps everything up to here.
    Checkpoint(Vec<Message>),
}

pub struct Agent {
    provider: crate::provider::Shared,
    pub model: Model,
    pub system: String,
    pub max_tokens: Option<u32>,
    pub effort: Option<Effort>,
    /// Where the programs work. A `cd` in one moves it, so the next program
    /// in this run starts there, and the app is told (`Update::Cwd`) to
    /// attach the session to that directory.
    pub cwd: std::sync::Mutex<PathBuf>,
    /// Key for learned limits (`provider/model`).
    pub key: String,
    /// The model's context window in tokens; 0 = unknown.
    pub window: u64,
    /// Models that write compaction summaries, tried in order.
    pub summarizers: Vec<Summarizer>,
    /// Shared across runs: background summaries and learned limits.
    pub compactor: Arc<Compactor>,
    /// Messages to steer the run: each becomes a user turn between model
    /// turns, and keeps the run going if it was about to end.
    pub inbox: Inbox,
    /// Tool rounds after which a run is cut off. `None` (the main agent):
    /// it works until it answers. Subagents set their own cap (16).
    pub max_turns: Option<usize>,
    /// Extra functions for the `js` tool (subagents).
    pub host: Option<Arc<dyn shroom_js::Host>>,
    /// The functions the model's programs call. Shroom's file and shell
    /// tools unless the app brings its own (or none).
    pub tools: Option<Arc<dyn shroom_js::Tools>>,
    /// Calls that outlived their timeout, still running: one per
    /// conversation, so later programs and turns reach them (`jobs.wait`).
    pub jobs: Arc<shroom_js::Jobs>,
    /// `write`/`edit` refuse.
    pub read_only: bool,
    /// `write`/`edit` refuse paths outside `cwd` (its own worktree).
    pub confine: bool,
    /// Groups this conversation's requests on one provider cache (one per
    /// session; its subagents share it, their prefix is the same).
    pub cache_key: Option<String>,
    /// Where programs the provider runs itself report while a model call
    /// streams: agy calls js over MCP mid-call, and its rows belong to the
    /// turn's updates like the program rows of native tool calls.
    turn: std::sync::Mutex<Option<UnboundedSender<Update>>>,
    /// Where images the model looks at are prepared and kept.
    pub images: PathBuf,
    /// Send [`Update::Checkpoint`] after every round of tool calls, so the
    /// app can save a run's work as it goes (the main agent; subagents' runs
    /// live in their own records).
    pub checkpoints: bool,
    /// The calls the provider ran itself during the model call in flight (agy
    /// keeps the conversation and calls shroom's tool over MCP), waiting for
    /// the run to write them into the history: nowhere else knows them.
    mcp: std::sync::Mutex<Vec<McpCall>>,
    /// Number of in-flight MCP tool calls (`Agent::js`). While > 0, `agy` is
    /// blocked waiting for shroom itself, so the stream's idle timeout pauses
    /// and restarts fresh once all MCP calls return.
    mcp_active: tokio::sync::watch::Sender<usize>,
    /// Conversation prefix before the current model call, for periodic
    /// mid-run checkpoints during long `agy` MCP turns.
    mcp_base: std::sync::Mutex<Option<Vec<Message>>>,
    /// When the last mid-run MCP checkpoint was emitted (throttles disk fsyncs).
    mcp_checkpointed: std::sync::Mutex<Option<std::time::Instant>>,
    /// Consecutive read-only programs across native and MCP calls.
    idle: std::sync::atomic::AtomicUsize,
    /// MCP `js` calls executed inside the current `Agent::run`.
    mcp_turns: std::sync::atomic::AtomicUsize,
    /// Set when an MCP loop keeps calling `js` past `max_turns`.
    mcp_limit: std::sync::atomic::AtomicBool,
    /// Cancels the in-flight `Agent::call` if an MCP loop hits `max_turns`.
    mcp_cancel: std::sync::Mutex<Option<CancellationToken>>,
}

/// One program the provider ran itself over MCP: what it asked for, and what
/// came back. Written into the history as a normal tool call and result, so
/// the session keeps it whoever reads it next.
#[derive(Clone)]
struct McpCall {
    id: String,
    name: String,
    arguments: Value,
    result: String,
    /// The images the program showed: the history carries them as the user
    /// message that follows the results, like a native call's.
    images: Vec<shroom_ai::Image>,
}

/// An id for a call the provider named its own way: the history pairs the call
/// with its result by it, so it is unique across the process, and across the
/// sessions one process keeps.
fn mcp_id() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("mcp-{n}")
}

/// Steering queue shared between an [`Agent`] run and whoever steers it.
pub type Inbox = Arc<std::sync::Mutex<Vec<String>>>;

/// Everything queued in `inbox`, oldest first.
pub fn drain(inbox: &Inbox) -> Vec<String> {
    inbox
        .lock()
        .map(|mut queue| std::mem::take(&mut *queue))
        .unwrap_or_default()
}

/// Outcome of [`Agent::run`], summed over every turn.
#[derive(Clone, Debug)]
pub struct Run {
    pub message: Message,
    pub stop: StopReason,
    pub usage: Usage,
    pub cost: Cost,
    pub turns: usize,
}

/// The js tool as agy sees it over MCP: the same name, description and schema
/// the model gets natively, so the two paths cannot drift apart.
pub fn js_mcp_tools() -> Vec<serde_json::Value> {
    let tool = js_tool();
    shroom_ai::agy::js_tools(&tool.description, tool.parameters)
}

fn js_tool() -> Tool {
    Tool::new(
        "js",
        "Run an async JavaScript program with read/write/edit/ls/sh. Returns console output and the return value.",
        json!({
            "type": "object",
            // title first: models emit keys in schema order, so the UI can
            // show the name while the code is still streaming.
            "properties": {
                "title": { "type": "string", "description": "What this program does, 2-6 words, e.g. \"Find the auth middleware\". Shown to the user." },
                "code": { "type": "string", "description": "Body of an async function." },
            },
            "required": ["title", "code"],
        }),
    )
}

fn cancelled() -> Error {
    Error::new(Kind::Cancelled, "cancelled")
}

/// Points the agent's `turn` at one model call's updates until dropped.
struct Serving<'a>(&'a std::sync::Mutex<Option<UnboundedSender<Update>>>);

impl<'a> Serving<'a> {
    fn new(
        turn: &'a std::sync::Mutex<Option<UnboundedSender<Update>>>,
        updates: &UnboundedSender<Update>,
    ) -> Self {
        if let Ok(mut turn) = turn.lock() {
            *turn = Some(updates.clone());
        }
        Self(turn)
    }
}

impl Drop for Serving<'_> {
    fn drop(&mut self) {
        if let Ok(mut turn) = self.0.lock() {
            *turn = None;
        }
    }
}

/// Counts one in-flight MCP tool call (`Agent::js`) until dropped, so the
/// stream's idle timeout pauses while shroom is running a tool for `agy`.
struct McpActive<'a>(&'a tokio::sync::watch::Sender<usize>);

impl<'a> McpActive<'a> {
    fn enter(counter: &'a tokio::sync::watch::Sender<usize>) -> Self {
        counter.send_modify(|n| *n += 1);
        Self(counter)
    }
}

impl Drop for McpActive<'_> {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n = n.saturating_sub(1));
    }
}

/// Minimum interval between mid-run MCP checkpoints (the first call checkpoints
/// immediately, and final/cancelled turns always persist all calls).
const MCP_CHECKPOINT_EVERY: Duration = Duration::from_secs(15);

/// Holds the base conversation snapshot for mid-run MCP checkpoints until dropped.
struct CheckpointBase<'a>(&'a std::sync::Mutex<Option<Vec<Message>>>);

impl<'a> CheckpointBase<'a> {
    fn new(
        base: &'a std::sync::Mutex<Option<Vec<Message>>>,
        last: &std::sync::Mutex<Option<std::time::Instant>>,
        messages: &[Message],
    ) -> Self {
        if let Ok(mut slot) = base.lock() {
            *slot = Some(messages.to_vec());
        }
        if let Ok(mut slot) = last.lock() {
            *slot = None;
        }
        Self(base)
    }
}

impl Drop for CheckpointBase<'_> {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.0.lock() {
            *slot = None;
        }
    }
}

/// Appends completed MCP calls to `assistant`, pushes `assistant` and each
/// tool result (plus any shown images) to `messages`, and returns `assistant`.
fn append_mcp(messages: &mut Vec<Message>, mut assistant: Message, ran: &[McpCall]) -> Message {
    for call in ran {
        assistant.content.push(Content::ToolCall {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments: call.arguments.clone(),
            thought_signatures: Vec::new(),
        });
    }
    messages.push(assistant.clone());
    let mut shown = Vec::new();
    for call in ran {
        messages.push(Message::tool(call.id.clone(), call.result.clone()));
        shown.extend(call.images.clone());
    }
    if !shown.is_empty() {
        messages.push(shroom_ai::image::user_message(SHOWN, shown));
    }
    assistant
}

/// One finished model call.
struct Reply {
    message: Message,
    stop: StopReason,
    usage: Usage,
    cost: Cost,
}

impl Agent {
    pub fn new(model: Model) -> Self {
        let mut system = SYSTEM.replace("{TOOLS}", shroom_js::bundled::prompt());
        if model.is_agy() {
            system.push_str(
                "\nEach js call over MCP times out after 180s; keep individual calls under ~150s (for longer commands, use a shorter {timeout} or poll background jobs with jobs.wait(id, {timeout: 120000})).\nTo visually inspect an image, PDF, audio, or video file, call the built-in `read_file` tool directly with its absolute path (agy offloads MCP tool images to disk instead of passing their pixels to your vision context). Keep using `js` for all text files, edits, and shell commands.",
            );
        }
        Self {
            provider: std::sync::Arc::new(shroom_ai::Client::new()),
            model,
            system,
            max_tokens: None,
            effort: None,
            cwd: std::sync::Mutex::new(
                std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            ),
            key: String::new(),
            window: 0,
            summarizers: Vec::new(),
            compactor: Arc::default(),
            inbox: Inbox::default(),
            max_turns: None,
            host: None,
            tools: Some(std::sync::Arc::new(shroom_js::Builtins)),
            jobs: Arc::default(),
            read_only: false,
            confine: false,
            cache_key: None,
            turn: std::sync::Mutex::new(None),
            images: std::env::temp_dir().join("shroom-images"),
            checkpoints: false,
            mcp: std::sync::Mutex::new(Vec::new()),
            mcp_active: tokio::sync::watch::channel(0).0,
            mcp_base: std::sync::Mutex::new(None),
            mcp_checkpointed: std::sync::Mutex::new(None),
            idle: std::sync::atomic::AtomicUsize::new(0),
            mcp_turns: std::sync::atomic::AtomicUsize::new(0),
            mcp_limit: std::sync::atomic::AtomicBool::new(false),
            mcp_cancel: std::sync::Mutex::new(None),
        }
    }

    /// Report the conversation after every round of tool calls.
    pub fn checkpoints(mut self) -> Self {
        self.checkpoints = true;
        self
    }

    /// Stream model calls with the app's own transport instead of shroom's
    /// client: the run loop, the tools and compaction do not change.
    pub fn provider(mut self, provider: impl Provider + 'static) -> Self {
        self.provider = std::sync::Arc::new(provider);
        self
    }

    /// The functions the model's programs call: another app's own set. Its
    /// docs replace the built-in ones in the system prompt.
    pub fn tools(mut self, tools: Arc<dyn shroom_js::Tools>) -> Self {
        self.system = self.system.replacen(shroom_js::TOOLS, tools.docs(), 1);
        self.tools = Some(tools);
        self
    }

    /// No tools at all: a program can only call what the host provides.
    pub fn without_tools(mut self) -> Self {
        self.system = self.system.replacen(shroom_js::TOOLS, "", 1);
        self.tools = None;
        self
    }

    /// Keep images the model looks at in `dir` (the app's image store).
    pub fn images(mut self, dir: impl Into<PathBuf>) -> Self {
        self.images = dir.into();
        self
    }

    /// Route this conversation's requests to one prompt cache.
    pub fn cache_key(mut self, key: impl Into<String>) -> Self {
        self.cache_key = Some(key.into());
        self
    }

    /// Keep this conversation's background jobs in `jobs`.
    pub fn jobs(mut self, jobs: Arc<shroom_js::Jobs>) -> Self {
        self.jobs = jobs;
        self
    }

    /// Steer this agent through `inbox`.
    pub fn inbox(mut self, inbox: Inbox) -> Self {
        self.inbox = inbox;
        self
    }

    /// Extra `js` functions; `docs` lists them for the model.
    pub fn host(mut self, host: Arc<dyn shroom_js::Host>, docs: &str) -> Self {
        self.host = Some(host);
        self.system.push_str("\n\n");
        self.system.push_str(docs);
        self
    }

    /// Queued steering messages, and notes about background jobs that
    /// ended or wait for input, become user turns; true if there were any.
    fn steer(&self, messages: &mut Vec<Message>, updates: &UnboundedSender<Update>) -> bool {
        let mut queued = drain(&self.inbox);
        for text in &queued {
            send(updates, Update::Steered(text.clone()));
        }
        for note in self.jobs.pending() {
            send(updates, Update::Job(note.clone()));
            queued.push(note);
        }
        if queued.is_empty() {
            return false;
        }
        // Consecutive user turns merge: strict providers reject two in a row.
        let text = queued.join("\n\n");
        match messages.last_mut() {
            Some(last) if last.role == Role::User => {
                last.content.push(Content::Text {
                    text: format!("\n\n{text}"),
                });
            }
            _ => messages.push(Message::user(text)),
        }
        true
    }

    /// Context handling: limits are learned under `key`, `window` is the
    /// model's context size, `summarizers` write compaction summaries.
    pub fn context(
        mut self,
        key: impl Into<String>,
        window: u64,
        summarizers: Vec<Summarizer>,
        compactor: Arc<Compactor>,
    ) -> Self {
        self.key = key.into();
        self.window = window;
        self.summarizers = summarizers;
        self.compactor = compactor;
        self
    }

    pub fn system(mut self, system: impl Into<String>) -> Self {
        self.system = system.into();
        self
    }

    pub fn effort(mut self, effort: Option<Effort>) -> Self {
        self.effort = effort;
        self
    }

    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = std::sync::Mutex::new(cwd.into());
        self
    }

    /// Runs the loop, appending every message (assistant and tool) to
    /// `messages`. On any error `messages` stays a valid conversation (every
    /// tool call answered), so the same run can simply be continued.
    pub async fn run(
        &self,
        messages: &mut Vec<Message>,
        updates: &UnboundedSender<Update>,
        cancel: &CancellationToken,
    ) -> Result<Run, Error> {
        let mut usage = Usage::default();
        let mut cost = Cost::default();

        // Messages queued before the run started go first.
        self.steer(messages, updates);
        self.idle.store(0, std::sync::atomic::Ordering::Relaxed);
        self.mcp_turns
            .store(0, std::sync::atomic::Ordering::Relaxed);
        self.mcp_limit
            .store(false, std::sync::atomic::Ordering::Relaxed);
        let mut turns = 0;
        loop {
            turns += 1;
            let run_cancel = cancel.child_token();
            if let Ok(mut slot) = self.mcp_cancel.lock() {
                *slot = Some(run_cancel.clone());
            }
            let reply = self.call(messages, updates, &run_cancel).await;
            if let Ok(mut slot) = self.mcp_cancel.lock() {
                *slot = None;
            }
            let reply = match reply {
                Ok(reply) => reply,
                Err(err) => {
                    // A stopped or failed agy turn may have already completed
                    // MCP calls: keep them in the history and sync the lane's
                    // seen prefix so neither history nor prompt cache is lost.
                    let ran = self
                        .mcp
                        .lock()
                        .map(|mut calls| std::mem::take(&mut *calls))
                        .unwrap_or_default();
                    if !ran.is_empty() {
                        append_mcp(messages, Message::assistant(Vec::new()), &ran);
                        shroom_ai::agy::mark_seen(&self.model, messages).await;
                    }
                    if self.mcp_limit.load(std::sync::atomic::Ordering::Relaxed)
                        && !cancel.is_cancelled()
                        && let Some(max) = self.max_turns
                    {
                        return Err(Error::new(
                            Kind::Other,
                            format!(
                                "stopped after {max} tool rounds without a final answer · say \"continue\" to keep going"
                            ),
                        ));
                    }
                    return Err(err);
                }
            };
            usage.input += reply.usage.input;
            usage.output += reply.usage.output;
            usage.cache_read += reply.usage.cache_read;
            usage.cache_write += reply.usage.cache_write;
            cost.input += reply.cost.input;
            cost.output += reply.cost.output;
            cost.total += reply.cost.total;
            send(updates, Update::Usage(usage));

            let message = reply.message;
            let calls: Vec<(String, String, Value)> = message
                .tool_calls()
                .map(|(id, name, arguments)| (id.to_string(), name.to_string(), arguments.clone()))
                .collect();
            // What the provider ran itself (agy's MCP calls, see `js`) is not
            // in its reply, and the session has to keep it: the run writes the
            // calls into the reply and their results after it, as if the model
            // had asked here. Read before the loop below, which runs only what
            // the reply asked for.
            let ran = self
                .mcp
                .lock()
                .map(|mut calls| std::mem::take(&mut *calls))
                .unwrap_or_default();
            let message = append_mcp(messages, message, &ran);
            if !ran.is_empty() {
                // The lane's session made these calls itself: it has seen
                // them, so the next turn sends only what comes after.
                shroom_ai::agy::mark_seen(&self.model, messages).await;
            }
            // A steering message that arrived meanwhile keeps the run going.
            if calls.is_empty() && !self.steer(messages, updates) {
                return Ok(Run {
                    message,
                    stop: reply.stop,
                    usage,
                    cost,
                    turns,
                });
            }
            // Every call gets an answer, even after a stop, so the history
            // stays valid. Images the programs showed follow all results in
            // one user message: tool results carry text only (genai), and
            // appending keeps the cached prefix intact.
            let mut shown = Vec::new();
            for (id, name, arguments) in calls {
                let result = if cancel.is_cancelled() {
                    "error: cancelled by the user before this call ran".to_string()
                } else {
                    let ran = self.program(&name, &arguments, updates, cancel).await;
                    let first = shroom_ai::image::numbered(messages).count() + shown.len() + 1;
                    let mut text = ran.text_with_labels(first);
                    if self.record_idle(ran.wrote) {
                        text.push_str(&format!("\n\n{}", nudge(IDLE_PROGRAMS)));
                        send(updates, Update::Nudge(IDLE_PROGRAMS));
                    }
                    shown.extend(ran.images);
                    text
                };
                messages.push(Message::tool(id, result));
            }
            if !shown.is_empty() {
                send(updates, Update::Shown(shown.clone()));
                messages.push(shroom_ai::image::user_message(SHOWN, shown));
            }
            if self.checkpoints {
                send(updates, Update::Checkpoint(messages.clone()));
            }
            if cancel.is_cancelled() {
                return Err(cancelled());
            }
            self.steer(messages, updates);
            // Only turns that asked for more work get here, so the cap never
            // cuts off a run that had just finished.
            let total_turns = turns + self.mcp_turns.load(std::sync::atomic::Ordering::Relaxed);
            if let Some(max) = self.max_turns
                && total_turns >= max
            {
                return Err(Error::new(
                    Kind::Other,
                    format!(
                        "stopped after {max} tool rounds without a final answer · say \"continue\" to keep going"
                    ),
                ));
            }
        }
    }

    /// What one model call sends: the history plus the current time,
    /// stamped fresh on the outgoing copy so every call knows what day
    /// (and hour) it is. The stored history is never rewritten: the stamp
    /// sits past everything cached, and the system prompt stays static.
    /// Putting the stamp in the system prompt instead would diverge
    /// before the history (it is the first message sent) and bust the
    /// prompt cache on every turn.
    fn request(&self, messages: &[Message]) -> Context {
        let mut sent = messages.to_vec();
        stamp(&mut sent);
        Context {
            system: Some(self.system.clone()),
            messages: sent,
            tools: vec![js_tool()],
            max_tokens: self.max_tokens,
            temperature: None,
            effort: self.effort,
            cache_key: self.cache_key.clone(),
        }
    }

    /// Tokens every call carries besides the messages: system prompt, tool
    /// schema, and room for the reply.
    fn fixed(&self) -> u64 {
        let reply = self
            .max_tokens
            .map_or_else(|| (self.limit() / 8).min(8_192), u64::from);
        compact::estimate_text(&self.system) + 300 + reply
    }

    fn limit(&self) -> u64 {
        self.compactor.limit(&self.key, self.window)
    }

    /// This conversation's request shape, for summaries that reuse its cache.
    fn prefix(&self) -> compact::Prefix {
        compact::Prefix {
            key: self.key.clone(),
            system: self.system.clone(),
            tools: vec![js_tool()],
            effort: self.effort,
            cache_key: self.cache_key.clone(),
            room: self.limit().saturating_sub(self.fixed()),
        }
    }

    /// Keep `messages` under the limit before a call: start a background
    /// summary past PREPARE, swap it in past SWAP.
    async fn fit(&self, messages: &mut Vec<Message>, updates: &UnboundedSender<Update>) {
        let limit = self.limit() as f64;
        let mut used = (compact::estimate(messages) + self.fixed()) as f64;
        // Old tool results go before anything is summarized: no model call,
        // and often enough on its own that the summary never happens.
        if used >= compact::PREPARE * limit {
            let (calls, freed) = compact::shed(messages);
            if calls > 0 {
                used = (compact::estimate(messages) + self.fixed()) as f64;
                send(updates, Update::Shed { calls, freed });
            }
        }
        if used >= compact::SWAP * limit {
            self.shrink(messages, updates, 0).await;
        } else if used >= compact::PREPARE * limit {
            self.compactor.prepare(
                messages,
                &self.summarizers,
                &self.provider,
                Some(&self.prefix()),
            );
        }
    }

    /// Compact `messages` to TARGET of the limit, starting at `level`.
    async fn shrink(
        &self,
        messages: &mut Vec<Message>,
        updates: &UnboundedSender<Update>,
        level: u8,
    ) {
        send(updates, Update::Compacting);
        let target = (compact::TARGET * self.limit() as f64) as u64;
        let outcome = self
            .compactor
            .shrink(
                messages,
                target,
                self.fixed(),
                level,
                &self.summarizers,
                &self.provider,
                Some(&self.prefix()),
            )
            .await;
        send(
            updates,
            Update::Compacted {
                before: outcome.before,
                after: outcome.after,
                by: outcome.by,
            },
        );
    }

    /// Fold the whole conversation into one summary now, whatever its size:
    /// the `/compact` command. Nothing is sent to the model afterwards.
    pub async fn compact(&self, messages: &mut Vec<Message>) -> compact::Outcome {
        let fixed = self.fixed();
        let before = compact::estimate(messages) + fixed;
        let usual = (compact::TARGET * self.limit() as f64) as u64;
        // Half of what it is now, or the usual target where that is smaller:
        // a forced compaction has to land below where it started.
        let target = usual.min(before / 2).max(fixed + 1);
        // Level 1: a fresh summary of everything (level 0 would reuse a
        // background summary that may only cover the first half).
        self.compactor
            .shrink(
                messages,
                target,
                fixed,
                1,
                &self.summarizers,
                &self.provider,
                Some(&self.prefix()),
            )
            .await
    }

    /// One model turn, retried on transient failures with backoff (honoring
    /// the provider's retry-after) and on empty replies. A context overflow
    /// never reaches the caller while compaction can still help: the limit is
    /// learned, the history compacted, and the call sent again.
    async fn call(
        &self,
        messages: &mut Vec<Message>,
        updates: &UnboundedSender<Update>,
        cancel: &CancellationToken,
    ) -> Result<Reply, Error> {
        self.fit(messages, updates).await;
        // Over the per-request image limits: the oldest become placeholders.
        shroom_ai::image::fit(messages);
        let _checkpoint_base = self
            .checkpoints
            .then(|| CheckpointBase::new(&self.mcp_base, &self.mcp_checkpointed, messages));
        let mut context = self.request(messages);
        let mut attempt = 0;
        let mut stalls = 0;
        let mut overflows = 0;
        let mut images_refused = false;
        loop {
            attempt += 1;
            send(updates, Update::Attempt);
            let wait = stall_wait(&self.model, stalls);
            let error = match self.attempt(&context, updates, cancel, wait).await {
                Ok(reply) if !empty(&reply.message) => return Ok(reply),
                Ok(_) => Error::new(Kind::Empty, "the model returned an empty reply"),
                Err(error) => error,
            };
            // A provider that refuses an image (format, size, or no vision):
            // every image becomes its placeholder once, then the call is
            // resent. A bad image never costs the turn or loops.
            if error.kind == Kind::Request
                && !images_refused
                && refuses_images(&error)
                && shroom_ai::image::drop_oldest(messages, 0, "the provider refused it") > 0
            {
                images_refused = true;
                attempt -= 1;
                context = self.request(messages);
                continue;
            }
            if error.kind == Kind::Overflow && overflows < OVERFLOW_ATTEMPTS {
                let sent = compact::estimate(&context.messages) + self.fixed();
                self.compactor.learn(&self.key, &error, sent);
                // First the background summary if one exists, then harder.
                self.shrink(messages, updates, overflows.min(2)).await;
                overflows += 1;
                attempt -= 1;
                context = self.request(messages);
                continue;
            }
            if error.kind == Kind::Stalled {
                stalls += 1;
            }
            let limit = match error.kind {
                Kind::Empty => EMPTY_ATTEMPTS,
                Kind::Stalled => STALL_ATTEMPTS,
                _ => MAX_ATTEMPTS,
            };
            if !error.retryable() || attempt >= limit {
                return Err(error);
            }
            let wait = backoff(&error, attempt);
            send(
                updates,
                Update::Retry {
                    attempt: attempt + 1,
                    max: limit,
                    secs: wait.as_secs_f64(),
                    reason: reason(&error),
                },
            );
            tokio::select! {
                () = cancel.cancelled() => return Err(cancelled()),
                () = tokio::time::sleep(wait) => {}
            }
        }
    }

    /// Stream one model call. A stall (no meaningful data for `stall`) or
    /// a stream that ends before its done event is a retryable error.
    async fn attempt(
        &self,
        context: &Context,
        updates: &UnboundedSender<Update>,
        cancel: &CancellationToken,
        stall: Duration,
    ) -> Result<Reply, Error> {
        let _serving = Serving::new(&self.turn, updates);
        let mut stream = self.provider.stream(&self.model, context);
        let mut deadline = tokio::time::Instant::now() + stall;
        let mut paused = Duration::ZERO;
        let mut was_paused = false;
        let mut mcp_active = self.mcp_active.subscribe();
        // Tool-call arguments as they stream, for the "writing" row.
        let mut drafts: Vec<String> = Vec::new();
        let mut drafted = (None, 0);
        loop {
            let next = loop {
                if *mcp_active.borrow_and_update() > 0 {
                    was_paused = true;
                    // shroom is running an MCP tool call for agy; agy stays
                    // quiet on stdout until it finishes, so pause the stall
                    // wait while tools run — but only for so long in total:
                    // a tool that never returns must not pin the turn.
                    let left = PAUSE_MAX.saturating_sub(paused);
                    if left.is_zero() {
                        return Err(Error::new(
                            Kind::Stalled,
                            format!(
                                "no data from the provider for {}s while a tool ran",
                                PAUSE_MAX.as_secs()
                            ),
                        ));
                    }
                    tokio::select! {
                        () = cancel.cancelled() => return Err(cancelled()),
                        next = stream.next() => break Ok(next),
                        Ok(()) = mcp_active.changed() => continue,
                        () = tokio::time::sleep(left) => {
                            paused = PAUSE_MAX;
                            continue;
                        }
                    }
                } else {
                    if was_paused {
                        // The tools just finished: the provider gets a
                        // full wait for its next byte again.
                        deadline = tokio::time::Instant::now() + stall;
                        paused = Duration::ZERO;
                        was_paused = false;
                    }
                    tokio::select! {
                        () = cancel.cancelled() => return Err(cancelled()),
                        next = tokio::time::timeout_at(deadline, stream.next()) => break next,
                        // An MCP tool call started (or ran quickly and
                        // finished): pause or restart the stall deadline.
                        Ok(()) = mcp_active.changed() => continue,
                    }
                }
            };
            let event = match next {
                Err(_) => {
                    return Err(Error::new(
                        Kind::Stalled,
                        format!("no data from the provider for {}s", stall.as_secs()),
                    ));
                }
                Ok(None) => {
                    return Err(Error::new(Kind::Network, "the response stream ended early"));
                }
                Ok(Some(event)) => event?,
            };
            if !meaningful(&event) {
                // An empty delta: not progress, and nothing to show.
                continue;
            }
            deadline = tokio::time::Instant::now() + stall;
            paused = Duration::ZERO;
            match event {
                Event::ThinkingDelta { delta, .. } => send(updates, Update::Thinking(delta)),
                Event::TextDelta { delta, .. } => send(updates, Update::Text(delta)),
                Event::ToolCallDelta { index, delta } => {
                    if drafts.len() <= index {
                        drafts.resize(index + 1, String::new());
                    }
                    drafts[index].push_str(&delta);
                    let code = draft_field(&drafts[index], "code");
                    let lines = code.lines().count().max(1);
                    // The model's own title; a leading comment until it comes.
                    let title = Some(draft_field(&drafts[index], "title"))
                        .filter(|title| !title.trim().is_empty())
                        .or_else(|| {
                            code.contains('\n')
                                .then(|| shroom_js::title(&code))
                                .flatten()
                        });
                    // One update per new line, not per token.
                    if (title.clone(), lines) != drafted {
                        drafted = (title.clone(), lines);
                        send(updates, Update::Drafting { title, lines });
                    }
                }
                Event::Done {
                    message,
                    stop,
                    usage,
                    cost,
                } => {
                    return Ok(Reply {
                        message,
                        stop,
                        usage,
                        cost,
                    });
                }
                _ => {}
            }
        }
    }

    /// Run one tool call. Anything the model sends is accepted when its
    /// intent is clear; otherwise the error says exactly how to call.
    async fn program(
        &self,
        name: &str,
        arguments: &Value,
        updates: &UnboundedSender<Update>,
        cancel: &CancellationToken,
    ) -> Ran {
        let (code, note) = match code_for(name, arguments) {
            Ok(found) => found,
            Err(error) => {
                send(
                    updates,
                    Update::Program {
                        title: format!("{name} (rejected)"),
                    },
                );
                send(
                    updates,
                    Update::ProgramDone {
                        calls: 0,
                        secs: 0.0,
                        error: Some(first_line(&error)),
                    },
                );
                return Ran::failed(format!("error: {error}"));
            }
        };
        send(
            updates,
            Update::Program {
                title: program_title(name, arguments, &code),
            },
        );
        let (log, mut calls) = tokio::sync::mpsc::unbounded_channel();
        // Until the program ends, not until the log closes: a call that
        // became a job keeps a sender alive for as long as the job runs.
        let wrote = std::sync::atomic::AtomicBool::new(false);
        let changed = |call: &shroom_js::Call| {
            if !call.running && call.ok && matches!(call.verb.as_str(), "write" | "edit") {
                wrote.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        };
        let forward = async {
            while let Some(log) = calls.recv().await {
                match log {
                    shroom_js::Report::Call(call) => {
                        changed(&call);
                        send(updates, Update::Call(call));
                    }
                    shroom_js::Report::Progress(tail) => {
                        send(updates, Update::CallProgress(tail));
                    }
                }
            }
            std::future::pending::<()>().await;
        };
        let limits = shroom_js::Limits {
            read_only: self.read_only,
            confine: self.confine,
            jobs: self.jobs.clone(),
            ..shroom_js::Limits::default()
        };
        // The engine checks this flag at every step, so a cancelled program
        // stops instead of running on after its future was dropped.
        // The interrupt handler asks the token itself: a task could not run
        // while the engine's CPU loop holds its thread, and the select below
        // never sees the cancel before the loop ends.
        let token = cancel.clone();
        let limits = shroom_js::Limits {
            stop: Some(Arc::new(move || token.is_cancelled())),
            ..limits
        };
        let cwd = self
            .cwd
            .lock()
            .map_or_else(|err| err.into_inner().clone(), |cwd| cwd.clone());
        let run = shroom_js::run_with_tools(
            &code,
            &cwd,
            limits,
            log,
            self.host.clone(),
            self.tools.clone(),
        );
        let started = std::time::Instant::now();
        let outcome = tokio::select! {
            () = cancel.cancelled() => {
                send(updates, Update::ProgramDone {
                    calls: 0,
                    secs: started.elapsed().as_secs_f64(),
                    error: Some("stopped by the user".into()),
                });
                return Ran::failed("error: cancelled by the user while the program ran; calls that finished kept their effects");
            }
            outcome = run => outcome,
            () = forward => unreachable!("forward never ends"),
        };
        // What it logged last, then no more: a job's later calls belong to
        // no program.
        while let Ok(log) = calls.try_recv() {
            match log {
                shroom_js::Report::Call(call) => {
                    changed(&call);
                    send(updates, Update::Call(call));
                }
                shroom_js::Report::Progress(tail) => {
                    send(updates, Update::CallProgress(tail));
                }
            }
        }
        drop(calls);
        // A program that `cd`d leaves the run there, and the session with it.
        if let Some(moved) = &outcome.cwd {
            if let Ok(mut cwd) = self.cwd.lock() {
                *cwd = moved.clone();
            }
            send(updates, Update::Cwd(moved.clone()));
        }
        send(
            updates,
            Update::ProgramDone {
                calls: outcome.calls,
                secs: outcome.elapsed.as_secs_f64(),
                error: outcome.error.as_deref().map(first_line),
            },
        );
        let text = spill(&outcome.text, &self.spill_dir());
        let mut ran = Ran::text(match note {
            Some(note) => format!("{note}\n{text}"),
            None => text,
        });
        ran.error = outcome.error.is_some();
        ran.wrote = wrote.load(std::sync::atomic::Ordering::Relaxed);
        // Prepared off the async thread: decoding and resizing are CPU work.
        let store = self.images.clone();
        let files = outcome.images;
        let prepared = tokio::task::spawn_blocking(move || {
            files
                .into_iter()
                .map(|file| (shroom_ai::image::prepare_file(&file, &store), file))
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();
        for (result, file) in prepared {
            match result {
                Ok(image) => ran.images.push(image),
                Err(why) => ran
                    .text
                    .push_str(&format!("\n(could not show {}: {why})", file.display())),
            }
        }
        ran
    }

    /// Runs one js program for an outside caller (the Gemini subscription's
    /// agy, which calls shroom's tools over MCP): its rows and the images it
    /// showed go to updates, as for a native call, and the result carries
    /// the text, whether it failed, and the images for agy's model.
    fn record_idle(&self, wrote: bool) -> bool {
        if wrote {
            self.idle.store(0, std::sync::atomic::Ordering::Relaxed);
            false
        } else {
            let streak = self.idle.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            streak == IDLE_PROGRAMS && !self.read_only
        }
    }

    pub async fn js(
        &self,
        arguments: &Value,
        updates: &UnboundedSender<Update>,
        cancel: &CancellationToken,
    ) -> ToolResult {
        let inside_turn = self.turn.lock().map(|turn| turn.is_some()).unwrap_or(false);
        if inside_turn && let Some(max) = self.max_turns {
            let step = self
                .mcp_turns
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                + 1;
            if step > max {
                if step > max + 2 {
                    self.mcp_limit
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                    if let Ok(slot) = self.mcp_cancel.lock()
                        && let Some(run_cancel) = slot.as_ref()
                    {
                        run_cancel.cancel();
                    }
                }
                return ToolResult::error(format!(
                    "error: stopped after {max} tool rounds; return your final report now without calling js"
                ));
            }
        }
        let _active = McpActive::enter(&self.mcp_active);
        let ran = self.program("js", arguments, updates, cancel).await;
        if !ran.images.is_empty() {
            send(updates, Update::Shown(ran.images.clone()));
        }
        // Numbered within this result: agy's conversation keeps its own.
        // Keep standard labels in shroom's saved history (`history_text`), but
        // for agy's MCP reply omit the raw base64 blobs (agy offloads MCP image
        // blocks to disk without feeding pixels to Gemini) and tell the model
        // the exact path to inspect via `read_file`.
        let mut history_text = ran.text_with_labels(1);
        let mut mcp_text = ran.text.clone();
        if self.record_idle(ran.wrote) {
            let note = format!("\n\n{}", nudge(IDLE_PROGRAMS));
            history_text.push_str(&note);
            mcp_text.push_str(&note);
            send(updates, Update::Nudge(IDLE_PROGRAMS));
        }
        for (offset, image) in ran.images.iter().enumerate() {
            let view_path = if std::path::Path::new(&image.name).is_absolute() {
                image.name.as_str()
            } else {
                image.path.to_str().unwrap_or(&image.name)
            };
            mcp_text.push_str(&format!(
                "\n{} (not shown inline by agy; call read_file with Path: \"{view_path}\" to view its pixels directly)",
                image.label(offset + 1)
            ));
        }
        // agy keeps the conversation and runs the tool itself, so this call
        // and its result exist nowhere else: the run writes them into the
        // history after the model call (see `run`). A call made after the
        // turn ended has no history to join and is left out.
        let inside_turn = self.turn.lock().map(|turn| turn.is_some()).unwrap_or(false);
        if inside_turn && let Ok(mut calls) = self.mcp.lock() {
            calls.push(McpCall {
                id: mcp_id(),
                name: "js".into(),
                arguments: arguments.clone(),
                result: history_text,
                images: ran.images.clone(),
            });
            if self.checkpoints {
                let due = self
                    .mcp_checkpointed
                    .lock()
                    .ok()
                    .is_some_and(|mut last| match *last {
                        Some(at) if at.elapsed() < MCP_CHECKPOINT_EVERY => false,
                        _ => {
                            *last = Some(std::time::Instant::now());
                            true
                        }
                    });
                if due
                    && let Some(mut snapshot) =
                        self.mcp_base.lock().ok().and_then(|base| base.clone())
                {
                    append_mcp(&mut snapshot, Message::assistant(Vec::new()), &calls);
                    send(updates, Update::Checkpoint(snapshot));
                }
            }
        }
        ToolResult {
            text: mcp_text,
            is_error: ran.error,
            images: Vec::new(),
        }
    }

    /// Where long program output is saved: `$TMPDIR/shroom-output`.
    fn spill_dir(&self) -> PathBuf {
        std::env::temp_dir().join("shroom-output")
    }
}

/// Starts the message that carries images programs showed.
const SHOWN: &str = "Images read by the programs above:";

/// Programs in a row that change no file before the model is reminded to
/// write: past this a run is usually circling (reading, re-planning).
pub const IDLE_PROGRAMS: usize = 15;

/// The reminder, added to the result of the program that hit the streak.
fn nudge(programs: usize) -> String {
    format!(
        "(shroom: {programs} programs in a row have changed no file. If this is a task that needs changes, stop researching: write the plan down (a design note or the task list) or start on the code now. If you are only answering a question or watching a run, ignore this.)"
    )
}

/// What one program left for the conversation: its result text and the
/// images it showed.
struct Ran {
    text: String,
    images: Vec<shroom_ai::Image>,
    /// The program failed, was stopped, or never ran.
    error: bool,
    /// It wrote or edited a file.
    wrote: bool,
}

impl Ran {
    fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            images: Vec::new(),
            error: false,
            wrote: false,
        }
    }

    fn failed(text: impl Into<String>) -> Self {
        Self {
            error: true,
            ..Self::text(text)
        }
    }

    /// The result text, then one label per shown image, numbered from
    /// `first` (they arrive in the message after the results).
    fn text_with_labels(&self, first: usize) -> String {
        let mut text = self.text.clone();
        for (offset, image) in self.images.iter().enumerate() {
            text.push_str(&format!(
                "\n{} (attached below)",
                image.label(first + offset)
            ));
        }
        text
    }
}

/// `text` as the model keeps it for the rest of the conversation: whole when
/// short, else head and tail plus the path of a file with all of it.
fn spill(text: &str, dir: &std::path::Path) -> String {
    let count = text.chars().count();
    if count <= RESULT_CHARS {
        return text.to_string();
    }
    let head: String = text.chars().take(RESULT_CHARS * 2 / 3).collect();
    let tail: String = text.chars().skip(count - RESULT_CHARS / 3).collect();
    let mut hasher = std::hash::DefaultHasher::new();
    std::hash::Hash::hash(text, &mut hasher);
    let path = dir.join(format!("{:016x}.txt", std::hash::Hasher::finish(&hasher)));
    // Tool output can hold secrets (env, keys in files): the folder is the
    // user's alone.
    let saved = std::fs::create_dir_all(dir)
        .and_then(|()| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
        })
        .and_then(|()| std::fs::write(&path, text));
    let whole = match saved {
        Ok(()) => format!(
            "full output ({count} characters) in {}; read it with read()",
            path.display()
        ),
        Err(_) => format!("{} characters cut", count - RESULT_CHARS),
    };
    format!("{head}\n…[{whole}]…\n{tail}")
}

fn first_line(text: &str) -> String {
    text.lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(160)
        .collect()
}

/// The provider's error is about an image in the request.
fn refuses_images(error: &Error) -> bool {
    let text = error.message.to_lowercase();
    ["image", "vision", "multimodal", "media type", "mime"]
        .iter()
        .any(|word| text.contains(word))
}

/// Nothing to show and nothing to do: no text and no tool call.
fn empty(message: &Message) -> bool {
    message.content.iter().all(|content| match content {
        Content::Text { text } => text.trim().is_empty(),
        Content::Thinking { .. } | Content::ReasoningDetail { .. } => true,
        Content::ToolCall { .. } | Content::Image(_) => false,
    })
}

/// 1, 2, 4, 8, 16 s (+ up to 25 % jitter), or what the provider asked for,
/// capped at a minute.
pub(crate) fn backoff(error: &Error, attempt: u32) -> Duration {
    if let Some(secs) = error.retry_after {
        return Duration::from_secs_f64(secs.clamp(0.5, 60.0));
    }
    let base = 2f64.powi(attempt.saturating_sub(1) as i32).min(30.0);
    let jitter = (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_millis())
        .unwrap_or(0)
        % 250) as f64
        / 1000.0;
    Duration::from_secs_f64(base * (1.0 + jitter))
}

fn reason(error: &Error) -> String {
    let status = error
        .status
        .map(|code| format!(" ({code})"))
        .unwrap_or_default();
    match error.kind {
        Kind::RateLimit => format!("rate limited{status}"),
        Kind::Overloaded => format!("provider overloaded{status}"),
        Kind::Network => "network error".into(),
        Kind::Stalled => "provider went silent".into(),
        Kind::Empty => "empty reply".into(),
        Kind::NotFound => format!("model not found{status}"),
        Kind::Refused => "content refused by the provider".into(),
        _ => error.message.clone(),
    }
}

/// The JS program for a tool call. Models sometimes call the functions as
/// tools (`sh`, `read_file`), rename the argument, or send the code as a
/// bare string; all of that runs, with a note so they learn the real shape.
fn code_for(name: &str, args: &Value) -> Result<(String, Option<String>), String> {
    let text = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| args.get(*key).and_then(Value::as_str))
            .map(str::to_string)
    };
    let quote = |value: &str| serde_json::to_string(value).unwrap_or_default();
    let hint = "The only tool is js: call it with {\"code\": \"...\"} and use read/write/edit/ls/sh inside, e.g. return await read('Cargo.toml')";
    let note = |as_js: &str| {
        Some(format!(
            "(note: there is only the js tool; your {name} call ran as: {as_js})"
        ))
    };
    let need = |what: &str| format!("{name} needs {what}. {hint}");
    match name {
        "js" | "javascript" | "code" | "run" | "eval" | "script" => {
            if let Some(code) = args.as_str() {
                return Ok((code.to_string(), None));
            }
            if args.is_null() {
                return Err("the js call's arguments were not valid JSON, most likely cut off at the output limit. Send a shorter program; write big files in several smaller calls.".into());
            }
            let code = text(&["code", "script", "source", "program", "js", "input", "body"])
                .ok_or_else(|| {
                    "js needs {\"code\": \"<body of an async function>\"}".to_string()
                })?;
            Ok((code, None))
        }
        "sh" | "bash" | "shell" | "exec" | "run_command" | "terminal" | "command" => {
            let cmd = text(&["cmd", "command", "script", "code", "input"])
                .ok_or_else(|| need("{\"cmd\": \"...\"}"))?;
            let code = format!("return await sh({})", quote(&cmd));
            Ok((code.clone(), note(&code)))
        }
        "read" | "read_file" | "cat" | "view" => {
            let path = text(&["path", "file", "file_path", "filename"])
                .ok_or_else(|| need("{\"path\": \"...\"}"))?;
            let code = format!("return await read({})", quote(&path));
            Ok((code.clone(), note(&code)))
        }
        "ls" | "list_dir" | "list" | "list_files" => {
            let path = text(&["path", "dir", "directory"]).unwrap_or_else(|| ".".into());
            let code = format!("return await ls({})", quote(&path));
            Ok((code.clone(), note(&code)))
        }
        "write" | "write_file" | "create_file" => {
            let path = text(&["path", "file", "file_path"])
                .ok_or_else(|| need("{\"path\", \"content\"}"))?;
            let content = text(&["content", "text", "contents", "data"])
                .ok_or_else(|| need("{\"path\", \"content\"}"))?;
            let code = format!(
                "await write({}, {}); return 'written'",
                quote(&path),
                quote(&content)
            );
            Ok((code, note(&format!("await write({}, …)", quote(&path)))))
        }
        "edit" | "edit_file" | "replace" | "str_replace" => {
            let path = text(&["path", "file", "file_path"])
                .ok_or_else(|| need("{\"path\", \"old\", \"new\"}"))?;
            let old = text(&["old", "old_text", "old_string", "old_str", "search"])
                .ok_or_else(|| need("{\"path\", \"old\", \"new\"}"))?;
            // No new text is a malformed call, not "delete it".
            let new = text(&["new", "new_text", "new_string", "new_str", "replace"])
                .ok_or_else(|| need("{\"path\", \"old\", \"new\"} (new may be \"\" to delete)"))?;
            let code = format!(
                "await edit({}, {}, {}); return 'edited'",
                quote(&path),
                quote(&old),
                quote(&new)
            );
            Ok((code, note(&format!("await edit({}, …)", quote(&path)))))
        }
        other => Err(format!("unknown tool '{other}'. {hint}")),
    }
}

/// The `key` string of partial tool-call JSON, decoded as far as it goes:
/// `{"code": "// read config\nconst a = await re` → `// read config⏎const a = await re`.
fn draft_field(partial: &str, key: &str) -> String {
    let quoted = format!("\"{key}\"");
    let Some(at) = partial.find(&quoted) else {
        return String::new();
    };
    let rest = partial[at + quoted.len()..].trim_start();
    let Some(rest) = rest.strip_prefix(':') else {
        return String::new();
    };
    let Some(body) = rest.trim_start().strip_prefix('"') else {
        return String::new();
    };
    let mut out = String::new();
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => break,
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => {}
                Some('u') => {
                    let hex: String = chars.by_ref().take(4).collect();
                    if let Some(c) = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                        out.push(c);
                    }
                }
                Some(other) => out.push(other),
                None => break,
            },
            c => out.push(c),
        }
    }
    out
}

/// What the log calls a program: the model's `title`, else a leading
/// `//` comment, else what was called. Never a line of code.
pub fn program_title(name: &str, arguments: &Value, code: &str) -> String {
    arguments
        .get("title")
        .and_then(Value::as_str)
        .map(|title| title.lines().next().unwrap_or_default().trim())
        .filter(|title| !title.is_empty())
        .map(|title| title.chars().take(80).collect())
        .or_else(|| shroom_js::title(code))
        .unwrap_or_else(|| match name {
            "js" => "program".into(),
            other => format!("{other} call"),
        })
}

fn send(updates: &UnboundedSender<Update>, update: Update) {
    let _ = updates.send(update);
}

/// Runs agy's calls to shroom's js tool. agy keeps the conversation, so each
/// call is one program on the chat's agent: same cwd, limits and jobs.
///
/// Agent futures are not Send (the JS engine holds non-Send state), so each
/// call runs on its own current-thread runtime in a blocking thread, the way
/// subagents do. The handler itself only passes messages, which keeps its
/// future Send for agy's server.
pub struct JsTool {
    /// Set once the turn's agent exists: the handler is needed to build the
    /// model, and the model to build the agent.
    agent: Arc<std::sync::OnceLock<Arc<Agent>>>,
    cancel: CancellationToken,
}

impl JsTool {
    /// A handler whose agent is filled in by [`JsTool::bind`].
    pub fn new(cancel: CancellationToken) -> (Self, Arc<std::sync::OnceLock<Arc<Agent>>>) {
        let slot = Arc::new(std::sync::OnceLock::new());
        (
            Self {
                agent: slot.clone(),
                cancel,
            },
            slot,
        )
    }
}

impl shroom_ai::agy_mcp::ToolHandler for JsTool {
    fn call(&self, name: &str, arguments: Value) -> shroom_ai::agy_mcp::Call {
        if name != "js" {
            let result = ToolResult::error(format!("error: unknown tool {name}"));
            return Box::pin(async move { result });
        }
        let Some(agent) = self.agent.get().cloned() else {
            return Box::pin(async { ToolResult::error("error: the agent is not ready yet") });
        };
        // The model call that asked for it: its rows show in that turn.
        let updates = agent.turn.lock().ok().and_then(|turn| turn.clone());
        let call_cancel = self.cancel.child_token();
        Box::pin(async move {
            struct CancelOnDrop(CancellationToken);
            impl Drop for CancelOnDrop {
                fn drop(&mut self) {
                    self.0.cancel();
                }
            }
            let _cancel_guard = CancelOnDrop(call_cancel.clone());
            let (reply, answer) = tokio::sync::oneshot::channel();
            let job = move || {
                let result = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime.block_on(async {
                        // Called outside a model call (agy running on after
                        // shroom stopped reading): the program still runs,
                        // but there is no turn to show it in.
                        let updates =
                            updates.unwrap_or_else(|| tokio::sync::mpsc::unbounded_channel().0);
                        agent.js(&arguments, &updates, &call_cancel).await
                    }),
                    Err(err) => {
                        ToolResult::error(format!("error: cannot start the js runtime: {err}"))
                    }
                };
                let _ = reply.send(result);
            };
            tokio::task::spawn_blocking(job);
            answer
                .await
                .unwrap_or_else(|_| ToolResult::error("error: the js program was lost"))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_request_carries_the_current_time_and_history_is_untouched() {
        let agent = Agent::new(Model::openai("unused"));
        let history = vec![
            Message::user("go"),
            Message::assistant(vec![Content::ToolCall {
                id: "1".into(),
                name: "js".into(),
                arguments: json!({"code": "return 1"}),
                thought_signatures: Vec::new(),
            }]),
            Message::tool("1", "1"),
        ];
        let sent = agent.request(&history);
        // The system prompt is static: a fresh stamp there would sit
        // before the whole history and bust the prompt cache every turn.
        let system = sent.system.as_deref().expect("system");
        assert_eq!(system, agent.system, "system prompt is never restamped");
        assert!(!system.contains("Current time:"), "{system}");
        // The stamp rides at the tail: the last message is a tool
        // result, so it comes as its own user turn after it, and
        // everything before it is the stored history unchanged.
        assert_eq!(sent.messages.len(), history.len() + 1);
        assert_eq!(sent.messages[..history.len()], history[..]);
        let stamp = sent.messages.last().expect("stamped");
        assert_eq!(stamp.role, Role::User);
        let line = stamp.text();
        assert!(line.starts_with("[Current time: "), "{line}");
        assert!(line.contains("UTC"), "offset named: {line}");
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        assert!(line.contains(&today), "today is {today}: {line}");
        // What was stored did not change: no stamp in the history itself.
        assert!(!history.iter().any(|m| m.text().contains("Current time:")));
    }

    #[test]
    fn stamp_joins_a_user_tail_and_starts_an_empty_history() {
        // stamp() appends to the tail, whatever ends the history.
        let mut tail = vec![Message::user("last")];
        stamp(&mut tail);
        assert_eq!(tail.len(), 1, "no new turn after a user message");
        assert!(tail[0].text().contains("Current time:"));

        let mut empty: Vec<Message> = Vec::new();
        stamp(&mut empty);
        assert_eq!(empty.len(), 1);
        assert_eq!(empty[0].role, Role::User);

        // request() stamps the outgoing copy the same way, and leaves
        // the system prompt (the first message on the wire) unmarked.
        let agent = Agent::new(Model::openai("unused"));
        let sent = agent.request(&[Message::user("last")]);
        assert_eq!(sent.messages.len(), 1);
        assert!(sent.messages[0].text().contains("Current time:"));
        assert!(!sent.system.as_deref().unwrap().contains("Current time:"));
    }

    #[test]
    fn long_output_spills_to_a_file_and_short_output_stays() {
        let dir = std::env::temp_dir().join(format!("shroom-spill-{}", std::process::id()));
        assert_eq!(spill("short", &dir), "short");
        let long = format!("HEAD{}TAIL", "x".repeat(20_000));
        let kept = spill(&long, &dir);
        assert!(kept.len() < RESULT_CHARS + 300, "{}", kept.len());
        assert!(kept.starts_with("HEAD") && kept.ends_with("TAIL"));
        let path = kept
            .split(" in ")
            .nth(1)
            .and_then(|rest| rest.split(';').next())
            .unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap(), long, "nothing lost");
        assert_eq!(
            spill(&long, &dir),
            kept,
            "same output, same text: cache-stable"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn long_sh_output_spills_exact_full_result_to_file() {
        let dir = std::env::temp_dir().join(format!("shroom-sh-spill-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (log, _rx) = tokio::sync::mpsc::unbounded_channel();
        let outcome = shroom_js::run(
            "return (await sh(\"printf HEAD; printf 'x%.0s' {1..20000}; printf TAIL\")).out;",
            &dir,
            shroom_js::Limits::default(),
            log,
        )
        .await;
        assert_eq!(outcome.error, None);
        let kept = spill(&outcome.text, &dir);
        let path = kept
            .split(" in ")
            .nth(1)
            .and_then(|rest| rest.split(';').next())
            .unwrap();
        let saved = std::fs::read_to_string(path).unwrap();
        let expected = format!("HEAD{}TAIL", "x".repeat(20_000));
        assert_eq!(saved, expected, "spill file holds exact full output");
        assert!(!saved.contains("Total output lines:"));
        assert!(!saved.contains("characters truncated"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn tool_call_shenanigans_are_accepted_or_explained() {
        let ok = |name: &str, args: Value| code_for(name, &args).map(|(code, _)| code);
        assert_eq!(ok("js", json!({"code": "return 1"})).unwrap(), "return 1");
        assert_eq!(
            ok("js", json!("return 2")).unwrap(),
            "return 2",
            "bare string"
        );
        assert_eq!(
            ok("js", json!({"script": "return 3"})).unwrap(),
            "return 3",
            "renamed field"
        );
        assert_eq!(
            ok("bash", json!({"command": "ls -la"})).unwrap(),
            "return await sh(\"ls -la\")"
        );
        assert_eq!(
            ok("read_file", json!({"file_path": "a.rs"})).unwrap(),
            "return await read(\"a.rs\")"
        );
        assert!(
            ok("js", Value::Null).unwrap_err().contains("cut off"),
            "truncated arguments"
        );
        assert!(
            ok("browse", json!({}))
                .unwrap_err()
                .contains("only tool is js")
        );
        assert!(
            code_for("bash", &json!({"command": "x"}))
                .unwrap()
                .1
                .unwrap()
                .contains("only the js tool")
        );
    }

    #[test]
    fn drafts_decode_partial_json() {
        assert_eq!(draft_field("", "code"), "");
        assert_eq!(draft_field("{\"co", "code"), "");
        assert_eq!(
            draft_field("{\"code\": \"// read config", "code"),
            "// read config"
        );
        // JSON escapes: newline, quote, backslash, unicode.
        let json = r#"{"code":"// read config\nlet a = \"q\" + '\\' + '\u00e9'"#;
        assert_eq!(
            draft_field(json, "code"),
            "// read config\nlet a = \"q\" + '\\' + 'é'"
        );
        assert_eq!(
            draft_field(r#"{"code": "a\nb", "x": 1}"#, "code"),
            "a\nb",
            "stops at the closing quote"
        );
        assert_eq!(
            draft_field(r#"{"code": "a\"#, "code"),
            "a",
            "dangling escape"
        );
    }

    #[test]
    fn programs_are_named_by_the_model() {
        let code = "const [c, t] = await Promise.all([";
        assert_eq!(
            program_title(
                "js",
                &json!({"title": "Map the crates", "code": code}),
                code
            ),
            "Map the crates"
        );
        assert_eq!(
            program_title("js", &json!({"code": code}), code),
            "program",
            "never a line of code"
        );
        assert_eq!(
            program_title(
                "js",
                &json!({"title": "  ", "code": "// list files\nx"}),
                "// list files\nx"
            ),
            "list files"
        );
        assert_eq!(
            program_title("bash", &json!({"command": "ls"}), "return await sh(\"ls\")"),
            "bash call"
        );
        assert_eq!(
            draft_field(r#"{"title": "Run the tes"#, "title"),
            "Run the tes",
            "the title shows while it streams"
        );
        let tool = js_tool();
        assert_eq!(tool.parameters["required"], json!(["title", "code"]));
    }

    #[test]
    fn stall_wait_grows_with_stalls_and_caps() {
        let http = Model::compatible("http://127.0.0.1:9", "KEY", "fake");
        assert!(stall_wait(&http, 1) > stall_wait(&http, 0));
        assert!(stall_wait(&http, 2) > stall_wait(&http, 1));
        assert_eq!(stall_wait(&http, 40), Duration::from_secs(1800));
        // A local sub thinks longer before its first byte.
        let agy = Model::agy("gemini-4-neon-high");
        assert!(stall_wait(&agy, 0) >= stall_wait(&http, 0));
    }

    #[test]
    fn empty_deltas_are_not_progress() {
        let text = |delta: &str| Event::TextDelta {
            index: 0,
            delta: delta.to_string(),
        };
        assert!(!meaningful(&text("")));
        assert!(meaningful(&text("x")));
        assert!(!meaningful(&Event::ThinkingDelta {
            index: 0,
            delta: String::new()
        }));
        assert!(meaningful(&Event::Start));
    }

    #[test]
    fn retry_policy() {
        let mut error = Error::new(Kind::RateLimit, "slow down");
        assert!(error.retryable());
        error.retry_after = Some(7.0);
        assert_eq!(backoff(&error, 1), Duration::from_secs(7));
        let fresh = Error::new(Kind::Overloaded, "x");
        assert!(backoff(&fresh, 1) < Duration::from_millis(1300));
        assert!(backoff(&fresh, 4) >= Duration::from_secs(8));
        for kind in [Kind::Auth, Kind::Billing, Kind::Request, Kind::Cancelled] {
            assert!(!Error::new(kind, "x").retryable(), "{kind:?}");
        }
        assert!(empty(&Message::assistant(vec![Content::Thinking {
            signature: None,
            text: "hm".into()
        }])));
    }

    #[test]
    fn system_prompt_lists_the_tools() {
        let agent = Agent::new(Model::openai("unused"));
        assert!(agent.system.contains("edit(path, old, new"));
        // First in the list: what it changes is what the rest resolve against.
        let tools = agent
            .system
            .find("cd(path) -> string")
            .expect("cd is listed");
        let read = agent
            .system
            .find("read(path, {offset?")
            .expect("read is listed");
        assert!(tools < read, "cd comes first");
        assert!(
            agent.system.contains("a session-level move, not a shell"),
            "and the prompt says when a cd is for"
        );
        assert!(
            agent
                .system
                .contains("not how to\nreach another directory for one call"),
            "and that it is not a way to run one command elsewhere"
        );
        // The bundled tools come with a table of what to prefer over the
        // classic commands, so a model reaches for them on its own.
        assert!(agent.system.contains("grep → rg"), "the instead-of table");
        assert!(
            agent.system.contains("cargo test → cargo nextest"),
            "and the cargo one"
        );
        assert!(!agent.system.contains("{TOOLS}"));
        assert!(!agent.system.contains("call the built-in `read_file`"));
        let agy_agent = Agent::new(Model::agy("gemini-4-neon-high"));
        assert!(
            agy_agent.system.contains("call the built-in `read_file`"),
            "agy prompt directs media reads to read_file"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn agy_js_directs_images_to_read_file_and_notifies_ui() {
        let dir = std::env::temp_dir().join(format!("shroom-agy-img-js-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let img_path = dir.join("sample.png");
        let mut png = Vec::new();
        ::image::DynamicImage::ImageRgb8(::image::RgbImage::new(4, 4))
            .write_to(
                &mut std::io::Cursor::new(&mut png),
                ::image::ImageFormat::Png,
            )
            .unwrap();
        std::fs::write(&img_path, png).unwrap();

        let agent = Agent::new(Model::agy("gemini-4-neon-high"))
            .cwd(&dir)
            .images(dir.join("store"));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let args = json!({"title": "Read sample image", "code": "return await read('sample.png')"});
        let result = agent.js(&args, &tx, &cancel).await;
        drop(tx);
        let mut shown = 0usize;
        while let Ok(update) = rx.try_recv() {
            if let Update::Shown(images) = update {
                shown += images.len();
            }
        }
        let _ = std::fs::remove_dir_all(&dir);

        assert!(!result.is_error, "{}", result.text);
        assert_eq!(shown, 1, "UI still receives the thumbnail");
        assert!(
            result.images.is_empty(),
            "do not send base64 image blocks that agy offloads without showing"
        );
        assert!(
            result.text.contains("read_file") && result.text.contains("sample.png"),
            "tells agy the exact path for read_file: {}",
            result.text
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn agy_js_nudges_after_idle_streak_and_enforces_max_turns() {
        let mut agent = Agent::new(Model::agy("gemini-4-neon-high"));
        agent.max_turns = Some(2);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        {
            let mut turn = agent.turn.lock().unwrap();
            *turn = Some(tx.clone());
        }
        // Reset idle to near threshold to test MCP streak nudge cleanly, then reset max_turns test.
        agent
            .idle
            .store(IDLE_PROGRAMS - 1, std::sync::atomic::Ordering::Relaxed);
        let args = json!({"title": "noop", "code": "return 1"});
        let first = agent.js(&args, &tx, &cancel).await;
        assert!(!first.is_error, "{}", first.text);
        assert!(
            first.text.contains("programs in a row"),
            "expected idle nudge on MCP call: {}",
            first.text
        );
        let mut nudged = false;
        while let Ok(u) = rx.try_recv() {
            if matches!(u, Update::Nudge(IDLE_PROGRAMS)) {
                nudged = true;
            }
        }
        assert!(nudged);

        let second = agent.js(&args, &tx, &cancel).await;
        assert!(!second.is_error, "{}", second.text);
        let over = agent.js(&args, &tx, &cancel).await;
        assert!(over.is_error, "expected turn limit error: {}", over.text);
        assert!(over.text.contains("stopped after 2 tool rounds"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn js_tool_cancels_program_when_dropped() {
        use shroom_ai::agy_mcp::ToolHandler;
        let cancel = CancellationToken::new();
        let (handler, slot) = JsTool::new(cancel.clone());
        let agent = Arc::new(Agent::new(Model::agy("gemini-4-neon-high")));
        let _ = slot.set(agent);
        let fut = handler.call(
            "js",
            json!({"title": "sleep", "code": "await sh('sleep 10', {timeout: 15000}); return 1;"}),
        );
        let mut fut = Box::pin(fut);
        // Poll once so spawn_blocking starts, then drop the future immediately.
        let started = tokio::time::timeout(Duration::from_millis(50), &mut fut).await;
        assert!(started.is_err());
        drop(fut);
        assert!(!cancel.is_cancelled(), "parent token stays intact");
    }
}
