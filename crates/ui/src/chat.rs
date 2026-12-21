//! The chat controller both clients run. It owns the session client, the agent
//! worker thread, the prompt editor, scroll and the picker. Clients feed it
//! keys, clicks and pastes, and paint the [`Frame`] it returns; nothing here
//! knows about terminals or gpui.

use std::ops::Range;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use shroom_client::Client;
use shroom_core::Action;
use shroom_core::DocId;
use shroom_harness::ai::catalog::{Catalog, Entry};
use shroom_harness::ai::{Content, Effort, Error as AiError, Kind, Message, Model, Usage};
use shroom_harness::engine::agents::{
    DOCS as AGENT_DOCS, Event as AgentEvent, Info as AgentInfo, Spec, Status,
};
use shroom_harness::engine::{
    Agent, Agents, CancellationToken, Compactor, Inbox, Run, Slot, Store, Summarizer,
    Update as AgentUpdate, git, transcript,
};
use unicode_width::UnicodeWidthStr;

use crate::command;
use crate::editor::Editor;
use crate::layout::{self, ACCENT, DIM, Laid, Paint, Row, TEXT, run};
use crate::motion::{self, Ease, Key as Anim, MENU_CLOSED_SCALE, Motions, Spring};
use crate::popup::{self, Popup};
use crate::{Clock, Item, Mode, NIGHT, Picker, hints, spinner_word};

/// Keys after the client has translated its native event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Enter,
    Tab,
    Backspace,
    Delete,
    Esc,
    Left,
    Right,
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    /// A function key: F1 = 1 … F12 = 12.
    F(u8),
    /// ctrl+insert copies, shift+insert pastes (the CUA keys).
    Insert,
}

/// One shape for a key however the terminal or window reported it: ctrl
/// with an upper-case letter is that letter with shift (ctrl+shift+c comes
/// as `C` from some, as `c` with shift from others).
fn normalize(key: Key, mut mods: Mods) -> (Key, Mods) {
    match key {
        Key::Char(c) if mods.ctrl && c.is_ascii_uppercase() => {
            mods.shift = true;
            (Key::Char(c.to_ascii_lowercase()), mods)
        }
        _ => (key, mods),
    }
}

/// Modifier keys held with a key or click.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mods {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
}

/// What the client must do after an input.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Redraw,
    Quit,
    /// Put this text on the system clipboard (each client has its own way).
    Copy(String),
    /// Open this with the system (an image in its viewer, a URL in the browser).
    Open(PathBuf),
}

/// Mouse cursor a client should show over a row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cursor {
    Default,
    /// Something clickable (copy button, session name).
    Pointer,
    /// Editable text (the prompt).
    Text,
}

/// One screen, top to bottom: transcript, rule, input, status. Every row is
/// at most `cols` cells wide and there are exactly `rows` of them.
pub struct Frame {
    /// Cards behind transcript rows (prompts, code panels), in screen rows of
    /// the transcript (`top` may be above the first). The terminal shows
    /// their cells' background instead.
    pub cards: Vec<Card>,
    /// An empty session: what to show instead of a blank screen. The
    /// transcript rows already hold a text version of it.
    pub welcome: Option<Welcome>,
    /// For pixel clients: what their own chrome shows (header, sidebar,
    /// hint keys); None for the terminal.
    pub chrome: Option<Chrome>,
    /// Screen rows of the parts below the transcript.
    pub dock: Range<usize>,
    pub rule: usize,
    pub chips: Option<usize>,
    pub composer: Range<usize>,
    /// Screen row of the always-visible session/model/thinking/context line.
    pub info: usize,
    /// Screen row of the hints or notice line (the last row).
    pub status: usize,
    /// Opacity of the whole transcript (session switch, rewind), 0..1.
    pub content: f32,
    /// Columns of the centered content column (margin..margin+width).
    pub column: Range<usize>,
    pub rows: Vec<Row>,
    /// The first `viewport` rows are the transcript. Pixel clients draw them
    /// `shift` rows lower (0..1, smooth scrolling) with `above` peeking in on
    /// top; grid clients ignore both.
    pub viewport: usize,
    pub shift: f32,
    pub above: Option<Row>,
    /// Per row: column ranges that get a non-default mouse cursor.
    pub cursors: Vec<Vec<(Range<usize>, Cursor)>>,
    /// Scrollbars (transcript, prompt), drawn over the last column.
    pub bars: Vec<layout::Bar>,
    /// Overlay (session picker), drawn centered over the rows.
    pub popup: Option<Popup>,
    /// The screen row of the "working" line while an answer is coming, for
    /// clients that add a shimmer to it.
    pub busy: Option<usize>,
    /// A small card pinned to the top-right corner (the usage meter), drawn
    /// over the rows by clients that have a canvas.
    pub widget: Option<Widget>,
    /// Images on screen: clients that can draw pictures (the window, kitty)
    /// paint them over these cells; others show the half-block rows. Rows
    /// are screen rows (a picture cut by the edge reports its visible part
    /// with `skip` rows hidden above); `fade` is its opacity, 0..1.
    pub pictures: Vec<Shown>,
}

/// A small card pinned to a corner of the window: the usage meter. Plain
/// strings, so every client can draw it (a terminal as a bordered box, the
/// window as a floating panel).
#[derive(Clone, Debug, PartialEq)]
pub struct Widget {
    pub title: String,
    pub rows: Vec<String>,
}

/// A card behind a block of transcript rows.
#[derive(Clone, Debug, PartialEq)]
pub struct Card {
    pub top: isize,
    pub rows: usize,
    pub cols: Range<usize>,
    pub kind: layout::Panel,
    pub fade: f32,
}

/// The empty-session screen.
#[derive(Clone, Debug, PartialEq)]
pub struct Welcome {
    /// Where the agent works, `~` for home.
    pub folder: String,
    pub branch: Option<String>,
    pub model: String,
    /// The key variable the model needs when it is not set.
    pub missing_key: Option<String>,
    /// Example tasks; `Chat::use_starter` puts one in the prompt.
    pub starters: Vec<String>,
}

/// One session in the window's sidebar.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionItem {
    pub id: DocId,
    pub title: String,
    /// `4 turns · 2h`.
    pub detail: String,
    /// `answering`, `2 agents`, `stopped`, or empty.
    pub state: String,
    pub current: bool,
}

/// What a pixel client draws around the transcript.
#[derive(Clone, Debug, PartialEq)]
pub struct Chrome {
    pub title: String,
    pub folder: String,
    pub branch: Option<String>,
    pub model: String,
    /// `high thinking`.
    pub thinking: Option<String>,
    /// Share of the context window used, counting toward its new value.
    pub context: Option<f64>,
    pub sessions: Vec<SessionItem>,
    /// Sidebar openness, 0..1 (ctrl+b), gliding.
    pub sidebar: f32,
    /// Key hints, `ctrl+p commands`: `Chat::press` runs one.
    pub hints: Vec<String>,
    /// A notice in place of the hints: (text, good news, fade 0..1).
    pub notice: Option<(String, bool, f32)>,
    pub generating: bool,
    /// Something to send (the send button is live).
    pub can_send: bool,
    /// The model and its effort ladder (None: the model has no levels).
    pub effort: Option<EffortPanel>,
}

/// The window's model and effort panel (zeron's compact picker): a slider
/// over the model's effort levels and a link to the model list.
#[derive(Clone, Debug, PartialEq)]
pub struct EffortPanel {
    /// `High`, `Max`, … (capitalised).
    pub levels: Vec<String>,
    pub selected: usize,
    /// Opacity, 0 closed to 1 open (Compose's menu: fast effects).
    pub open: f32,
    /// Scale, 0.8 closed to 1 open (fast spatial: it overshoots).
    pub scale: f32,
    /// Asked open (the motion may still be on its way either way).
    pub expanded: bool,
}

/// One picture on screen.
#[derive(Clone, Debug, PartialEq)]
pub struct Shown {
    pub picture: layout::Picture,
    /// Rows of the picture cut off above the top edge.
    pub skip: usize,
    /// Rows visible.
    pub visible: usize,
    pub fade: f32,
}

/// What a running subagent is doing, for its live row.
#[derive(Default)]
struct AgentLive {
    started: Option<std::time::Instant>,
    /// Title of its current program (or "thinking").
    program: String,
    calls: Vec<(shroom_harness::js::Call, std::time::Instant)>,
}

/// Key hints on the status bar at once.
const HINTS: usize = 4;

/// Calls kept per running subagent (the dock shows the newest).
const AGENT_CALLS: usize = 3;
/// Dock rows per running subagent: its badge row and its newest call.
const DOCK_ROWS: usize = 2;

/// Queued steering messages shown above the prompt at most (older ones stay
/// queued; a last row says how many are left).
const QUEUED_ROWS: usize = 4;

/// Lines the job log dialog shows at once (past a status line).
const LOG_ROWS: usize = 12;
/// Lines of a plugin's card shown at once (↑/↓ scroll the rest).
const DIALOG_ROWS: usize = 14;
/// Lines of a job's output the dialog keeps (a long build says the same
/// thing a thousand times).
const LOG_LINES: usize = 400;
/// Characters of a job's output read for the dialog each frame.
const LOG_CHARS: usize = 60_000;

/// The transcript as the last frame showed it.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Seen {
    doc: Option<DocId>,
    width: usize,
    total: usize,
}

/// A part of the transcript held on its screen row while steps above and
/// below it fold or open, so the view does not jump.
struct Pin {
    doc: Option<DocId>,
    /// The part's key in [`Laid::anchors`].
    key: usize,
    /// Its screen row.
    row: usize,
    /// The scroll it last put the view at: one the reader changes lets go.
    scroll: Option<usize>,
}

/// A clicked step opening or closing: its body grows or shrinks a row at a
/// time under its header.
/// The process running an answer: a side file it keeps is someone else's
/// to recover only once that process is gone (or the machine restarted).
struct Owner {
    pid: u32,
    boot: String,
}

impl Owner {
    fn me() -> Self {
        Self {
            pid: std::process::id(),
            boot: Self::boot(),
        }
    }

    /// This boot's id (Linux); empty elsewhere.
    fn boot() -> String {
        std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .map(|id| id.trim().to_string())
            .unwrap_or_default()
    }

    fn line(&self) -> String {
        format!("shroom-run {} {}", self.pid, self.boot)
    }

    fn parse(line: &str) -> Option<Self> {
        let mut words = line.strip_prefix("shroom-run ")?.split(' ');
        let pid = words.next()?.parse().ok()?;
        let boot = words.next().unwrap_or_default().to_string();
        Some(Self { pid, boot })
    }

    /// Still answering: another live shroom of this boot. This process (a
    /// restart into a new build keeps its pid) never is: its runs ended.
    fn running(&self) -> bool {
        if self.pid == std::process::id() || self.boot != Self::boot() {
            return false;
        }
        std::fs::read_to_string(format!("/proc/{}/cmdline", self.pid))
            .is_ok_and(|cmdline| cmdline.contains("shroom"))
    }
}

#[derive(Clone, Copy)]
struct Folding {
    key: usize,
    open: bool,
}

/// Matches shown at once in the session picker.
const PICKER_ROWS: usize = 8;
/// How often a changing live run is streamed to other apps, and how often
/// it says it is still alive while waiting on the model or a tool.
const LIVE_SEND_EVERY: std::time::Duration = std::time::Duration::from_millis(80);
const LIVE_HEARTBEAT: std::time::Duration = std::time::Duration::from_secs(1);
/// A remote live tail whose heartbeats stopped this long ago is dropped.
const REMOTE_LIVE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
/// How long a passing notice stays: a done or a nudge, anything else.
const NOTICE_SHORT: std::time::Duration = std::time::Duration::from_secs(3);
const NOTICE_LONG: std::time::Duration = std::time::Duration::from_secs(8);

/// One prompt for the agent thread.
struct Job {
    doc: DocId,
    messages: Vec<Message>,
    model: Model,
    effort: Option<Effort>,
    cancel: CancellationToken,
    /// `provider/model`, for learned context limits.
    key: String,
    window: u64,
    summarizers: Vec<Summarizer>,
    /// Messages typed while this run works; it reads them between turns.
    inbox: Inbox,
    /// For subagents: which models exist.
    catalog: Catalog,
    /// Project-scoped key for this session's subagents, agy lanes and cache.
    scope: String,
    /// The session's checkpoint folder and this prompt's mark: the files
    /// are snapshotted around the run (rewind).
    checkpoint: (PathBuf, git::Mark),
    /// Persistent HOME for this session's agy process (`mycelium/agy/<project>/<doc>`),
    /// so restarts and idle evictions resume via `session/resume`.
    agy_home: PathBuf,
    /// What the plugins add to the `js` tool, with the docs that teach it.
    plugins: Option<(Arc<dyn shroom_harness::js::Host>, String)>,
}

enum Msg {
    Update(AgentUpdate),
    /// A subagent of some session changed or made progress.
    Agent(AgentEvent),
    /// A background job of `doc` has a note for the model (it ended, or
    /// waits for input).
    JobNote(DocId),
    /// An account's usage came back (from `/usage`, or after a rate limit).
    Usage(Result<shroom_harness::ai::usage::Usage, String>),
    /// A compaction run on its own thread finished. `trigger` is "manual"
    /// (`/compact`) or "idle" (written while nothing ran, kept until used).
    Compacted {
        trigger: &'static str,
        doc: DocId,
        /// Fingerprint of the messages that were summarized.
        hash: u64,
        messages: Vec<Message>,
        before: u64,
        after: u64,
        by: String,
    },
    /// The run ended; the messages are the full conversation after it.
    Done {
        doc: DocId,
        result: Result<Run, AiError>,
        messages: Vec<Message>,
        /// Files the run changed (from the turn's snapshots).
        changed: Vec<String>,
    },
}

struct Worker {
    jobs: Sender<Job>,
    msgs: Receiver<Msg>,
    /// Each conversation's background jobs, across its turns.
    doc_jobs: DocJobs,
    /// Back in from work that runs outside a run (compaction).
    out: Sender<Msg>,
}

type DocJobs = Arc<std::sync::Mutex<HashMap<DocId, Arc<shroom_harness::js::Jobs>>>>;

/// `doc`'s jobs, made on first use; a note from one wakes the chat
/// (`Msg::JobNote`), which starts a turn for it when `doc` is idle.
fn jobs_of(jobs: &DocJobs, doc: DocId, outbox: &Sender<Msg>) -> Arc<shroom_harness::js::Jobs> {
    let Ok(mut jobs) = jobs.lock() else {
        return Arc::default();
    };
    jobs.entry(doc)
        .or_insert_with(|| {
            let made = Arc::new(shroom_harness::js::Jobs::default());
            let outbox = std::sync::Mutex::new(outbox.clone());
            made.notify(move || {
                if let Ok(outbox) = outbox.lock() {
                    let _ = outbox.send(Msg::JobNote(doc));
                }
            });
            made
        })
        .clone()
}

/// Several hosts' functions in one `js` tool: each call goes to the host
/// that offers its name (subagents, then the plugins).
struct Hosts {
    hosts: Vec<Arc<dyn shroom_harness::js::Host>>,
    names: Vec<&'static str>,
}

impl Hosts {
    fn new(hosts: Vec<Arc<dyn shroom_harness::js::Host>>) -> Self {
        let mut names: Vec<&'static str> = Vec::new();
        for host in &hosts {
            for name in host.names() {
                if !names.contains(name) {
                    names.push(name);
                }
            }
        }
        Self { hosts, names }
    }

    fn owner(&self, name: &str) -> Option<&Arc<dyn shroom_harness::js::Host>> {
        self.hosts.iter().find(|host| host.names().contains(&name))
    }
}

impl shroom_harness::js::Host for Hosts {
    fn names(&self) -> &[&'static str] {
        &self.names
    }

    fn timeout(&self, name: &str, args: &[serde_json::Value]) -> Option<std::time::Duration> {
        self.owner(name)?.timeout(name, args)
    }

    fn target(&self, name: &str, args: &[serde_json::Value]) -> String {
        self.owner(name)
            .map(|host| host.target(name, args))
            .unwrap_or_default()
    }

    fn call<'a>(
        &'a self,
        name: &'a str,
        args: Vec<serde_json::Value>,
    ) -> shroom_harness::js::HostFuture<'a> {
        match self.owner(name) {
            Some(host) => host.call(name, args),
            None => Box::pin(async move { Err(format!("{name}: nobody offers it")) }),
        }
    }
}

/// Plugin names as `&'static str` (what [`shroom_harness::js::Host::names`] wants):
/// each distinct name is leaked once, however often plugins reload.
fn intern(name: &str) -> &'static str {
    static NAMES: std::sync::Mutex<Vec<&'static str>> = std::sync::Mutex::new(Vec::new());
    let mut names = NAMES.lock().unwrap_or_else(|err| err.into_inner());
    if let Some(known) = names.iter().find(|known| **known == name) {
        return known;
    }
    let leaked: &'static str = Box::leak(name.to_string().into_boxed_str());
    names.push(leaked);
    leaked
}

/// The functions plugins add to the model's `js` tool: a call goes to the
/// plugin that offered the name, with which session it is for.
struct PluginTools {
    ext: shroom_ext::Shared,
    names: Vec<&'static str>,
    session: String,
}

impl shroom_harness::js::Host for PluginTools {
    fn names(&self) -> &[&'static str] {
        &self.names
    }

    fn call<'a>(
        &'a self,
        name: &'a str,
        args: Vec<serde_json::Value>,
    ) -> shroom_harness::js::HostFuture<'a> {
        Box::pin(async move {
            let args = serde_json::to_string(&args).unwrap_or_else(|_| "[]".into());
            let ctx = plugin_ctx(&self.session, serde_json::Map::new());
            let reply = self.ext.lock().call_function(name, &args, &ctx)?;
            plugin_reply(name, &reply)
        })
    }
}

/// A plugin function's reply, `{"ok": value, "text": "log line"}` or
/// `{"error": "..."}`, as the `js` tool's result.
fn plugin_reply(name: &str, reply: &[u8]) -> shroom_harness::js::HostResult {
    let value: serde_json::Value = serde_json::from_slice(reply)
        .map_err(|_| format!("{name}: the plugin's answer is not JSON"))?;
    if let Some(error) = value.get("error").and_then(serde_json::Value::as_str) {
        return Err(error.to_string());
    }
    let text = value
        .get("text")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string();
    Ok((value.get("ok").cloned().unwrap_or_default(), text))
}

/// What a plugin hook is told about where it runs: the session (stable
/// across restarts, distinct across projects), the time, and `extra`.
fn plugin_ctx(session: &str, mut extra: serde_json::Map<String, serde_json::Value>) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64);
    extra.insert("session".into(), session.into());
    extra.insert("now".into(), now.into());
    extra.insert(
        "cwd".into(),
        serde_json::Value::String(
            std::env::current_dir()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
        ),
    );
    serde_json::Value::Object(extra).to_string()
}

/// Runs a plugin may start in a row on its own before the app stops
/// listening: whatever the plugin's own limits, a loop always ends. High
/// enough to stay out of a goal's way (it asks at 500 by default); a plugin
/// with no limit of its own still cannot loop forever.
const MAX_AUTO_RUNS: usize = 1000;

impl Worker {
    /// The agent runs on its own thread with its own tokio runtime, so neither
    /// client's event loop ever blocks on the network or a tool.
    fn spawn(compactor: Arc<Compactor>, app: shroom_mesh::AppStore, images: PathBuf) -> Self {
        let (jobs, inbox) = mpsc::channel::<Job>();
        let (outbox, msgs) = mpsc::channel::<Msg>();
        let doc_jobs = DocJobs::default();
        let shared = doc_jobs.clone();
        let out = outbox.clone();
        thread::spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            // Subagents outlive runs: their events flow whether or not a job runs.
            let (events, mut feed) = tokio::sync::mpsc::unbounded_channel();
            let load_app = app.clone();
            let save_app = app;
            let agents = Arc::new(Agents::with_store(
                move |scope: &str| {
                    let prefix = format!("agent/{scope}/");
                    load_app
                        .keys_with_prefix(&prefix)
                        .unwrap_or_default()
                        .into_iter()
                        .filter_map(|key| load_app.get(&key))
                        .collect()
                },
                move |scope: &str, id: &str, text: &str| {
                    save_app.set(&format!("agent/{scope}/{id}"), text);
                },
                Some(events),
            ));
            let agent_out = outbox.clone();
            runtime.spawn(async move {
                while let Some(event) = feed.recv().await {
                    if agent_out.send(Msg::Agent(event)).is_err() {
                        return;
                    }
                }
            });
            while let Ok(job) = inbox.recv() {
                let Job {
                    doc,
                    scope,
                    mut messages,
                    model,
                    effort,
                    cancel,
                    key,
                    window,
                    summarizers,
                    inbox: steer,
                    catalog,
                    checkpoint: (marks, mark),
                    agy_home,
                    plugins,
                } = job;
                let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                // ponytail: the first snapshot of a session hashes the checkout
                // once (git's stat cache makes later ones ~1 ms); a big repo
                // with large unignored files delays its first answer.
                let turn = git::begin_turn(&marks, &cwd, mark);
                let (chat_key, chat_model, chat_window) = (key.clone(), model.clone(), window);
                let spec = Spec {
                    cwd,
                    effort,
                    compactor: compactor.clone(),
                    summarizers: summarizers.clone(),
                    model: key.clone(),
                    resolve: Arc::new(move |wanted: &str| {
                        if wanted == chat_key {
                            return Some((chat_model.clone(), chat_window));
                        }
                        let entry = catalog.find(wanted)?;
                        Some((entry.model()?, entry.context))
                    }),
                    images: images.clone(),
                };
                let host = agents.host(scope.clone(), spec);
                let (host, docs) = match plugins {
                    Some((tools, docs)) => (
                        Arc::new(Hosts::new(vec![host, tools]))
                            as Arc<dyn shroom_harness::js::Host>,
                        format!("{AGENT_DOCS}\n\n{docs}"),
                    ),
                    None => (host, AGENT_DOCS.to_string()),
                };
                // A subscription model (agy) calls the js tool over MCP. Its
                // handler waits for this turn's agent, which is built from the
                // model, so the handler is created first and bound after.
                let (js, bound) = shroom_harness::engine::JsTool::new(cancel.clone());
                let model = if model.is_agy() {
                    model
                        .with_agy(
                            shroom_harness::engine::agents::chat_lane(&scope),
                            std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
                            shroom_harness::engine::js_mcp_tools(),
                            Arc::new(js),
                        )
                        .with_agy_home(agy_home)
                } else {
                    model
                };
                let agent = Arc::new(
                    Agent::new(model)
                        .effort(effort)
                        .context(key, window, summarizers, compactor.clone())
                        .inbox(steer)
                        .host(host, &docs)
                        .jobs(jobs_of(&shared, doc, &outbox))
                        .cache_key(format!("shroom-{scope}"))
                        .images(images.clone())
                        .checkpoints(),
                );
                let _ = bound.set(agent.clone());
                let (result, messages) = runtime.block_on(async {
                    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
                    let run = async move {
                        let result = agent.run(&mut messages, &tx, &cancel).await;
                        (result, messages)
                    };
                    let forward = async {
                        while let Some(update) = rx.recv().await {
                            let _ = outbox.send(Msg::Update(update));
                        }
                    };
                    let (done, ()) = tokio::join!(run, forward);
                    done
                });
                let changed = match turn {
                    Some(turn) => git::end_turn(&marks, turn),
                    None => Vec::new(),
                };
                if outbox
                    .send(Msg::Done {
                        doc,
                        result,
                        messages,
                        changed,
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        Self {
            jobs,
            msgs,
            doc_jobs,
            out,
        }
    }
}

/// Publish the models usable on this PC (with their thinking effort levels) so
/// remote devices on the mesh (e.g. Vibro on a phone without local API keys)
/// can show and select the exact PC model catalog and reasoning levels.
fn publish_available_models(app: &shroom_mesh::AppStore, catalog: &Catalog) {
    let list: Vec<serde_json::Value> = catalog
        .available()
        .into_iter()
        .map(|entry| {
            let efforts: Vec<&str> = entry.efforts.iter().map(|e| e.label()).collect();
            let default_effort = entry.default_effort().map(|e| e.label());
            let name = if entry.name.is_empty() {
                entry.id.clone()
            } else {
                entry.name.clone()
            };
            serde_json::json!({
                "id": entry.key(),
                "name": name,
                "providerId": entry.provider,
                "efforts": efforts,
                "defaultEffort": default_effort,
            })
        })
        .collect();
    if !list.is_empty()
        && let Ok(text) = serde_json::to_string(&list)
    {
        app.set("available_models", &text);
    }
}

/// models.dev list: Mycelium state at once, a fresh copy when it is stale.
fn catalog_feed(app: shroom_mesh::AppStore) -> Receiver<Catalog> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let with_extras = |catalog: Catalog, app: &shroom_mesh::AppStore| {
            let providers = app.get("providers");
            catalog
                .with_local_bytes(providers.as_deref().map(str::as_bytes))
                .with_agy(&agy_models())
        };
        let cached = app
            .get("models")
            .and_then(|text| Catalog::parse(&text).ok());
        let catalog = with_extras(cached.unwrap_or_default(), &app);
        publish_available_models(&app, &catalog);
        // Keep the list current in place: the catalog the UI holds shares
        // these entries, so an hourly refresh shows up without a resend.
        // Extras (the user's providers, agy's list) are folded back in on
        // every refresh, as at launch.
        let refresh_app = app.clone();
        let _ = catalog.spawn_refresher(None, move |fresh: Catalog| {
            let providers = refresh_app.get("providers");
            let next = fresh
                .with_local_bytes(providers.as_deref().map(str::as_bytes))
                .with_agy(&agy_models());
            publish_available_models(&refresh_app, &next);
            next
        });
        let mut sent = false;
        if !catalog.entries().is_empty() {
            sent = tx.send(catalog.clone()).is_ok();
        }
        // Always check models.dev on launch in the background; the cached
        // list is already on screen and stays if the network is unavailable.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            && let Ok((fresh, body)) = runtime.block_on(Catalog::fetch())
        {
            app.set("models", &body);
            app.set("models_at", &now.to_string());
            let next = with_extras(fresh, &app);
            publish_available_models(&app, &next);
            catalog.replace_with(next);
            if !sent {
                let _ = tx.send(catalog);
            }
        }
    });
    rx
}

/// The output of `agy models`, or nothing when agy is not installed.
fn agy_models() -> String {
    let mut command = std::process::Command::new("agy");
    command
        .arg("models")
        // Its progress lines are not the answer.
        .stderr(std::process::Stdio::null());
    shroom_harness::ai::detach::detach(&mut command)
        .output()
        .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
        .unwrap_or_default()
}

/// What the user picked, kept across restarts.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct Settings {
    /// `provider/model` (models.dev ids).
    model: String,
    effort: Option<Effort>,
    /// Show finished work (reasoning, programs, subagents) expanded; by
    /// default each step of it is one summary row. ctrl+o.
    #[serde(default)]
    details: bool,
    /// Models that write compaction summaries, tried in order; the chat
    /// model is the last resort. ctrl+k in the model picker toggles one.
    #[serde(default)]
    compaction: Vec<String>,
    /// The window's session sidebar is open (ctrl+b).
    #[serde(default = "open")]
    sidebar: bool,
    /// The window's density scale: 0 default, -1 comfortable, -2 compact
    /// (Material's density; compact by default, as Flutter has it on
    /// desktops).
    #[serde(default = "compact")]
    density: i8,
}

fn open() -> bool {
    true
}

fn compact() -> i8 {
    -2
}

/// The density after `scale`: compact → default → comfortable → compact.
fn next_density(scale: i8) -> i8 {
    match scale {
        0 => -1,
        -1 => -2,
        _ => 0,
    }
}

/// A density scale's name.
fn density_name(scale: i8) -> &'static str {
    match scale {
        0 => "default",
        -1 => "comfortable",
        _ => "compact",
    }
}

impl Settings {
    fn load(app: &shroom_mesh::AppStore) -> Self {
        let saved = app
            .get("settings")
            .and_then(|text| serde_json::from_str::<Settings>(&text).ok());
        saved.unwrap_or_else(|| Settings {
            // `deepseek-chat` is a legacy name for deepseek-flash with thinking
            // off, which garbles ~half its answers (measured 2026-10).
            model: std::env::var("SHROOM_MODEL")
                .unwrap_or_else(|_| "deepseek/deepseek-flash".into()),
            effort: None,
            details: false,
            compaction: Vec::new(),
            sidebar: true,
            density: compact(),
        })
    }

    /// Writes to the app's Mycelium state; mesh sync publishes it.
    fn save(&self, app: &shroom_mesh::AppStore) {
        let Ok(text) = serde_json::to_string_pretty(self) else {
            return;
        };
        app.set("settings", &text);
    }
}

/// The model and thinking level a session last used, so opening it again
/// (switching to it, `--resume`, a restart) brings them back.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
struct SessionModel {
    model: String,
    effort: Option<Effort>,
}

/// Model picker rows: the name on the left, then aligned columns flush right
/// (provider, context, price, `✻` thinks, `▣` sees images, `⟲N` Nth
/// compaction model). Every hint has the same width, so the columns line up
/// and the marks never get cut off; long names give way instead.
fn model_labels(entries: &[&Entry], compaction: &[String]) -> (Vec<String>, String) {
    let context = |entry: &Entry| match entry.context {
        n if n >= 1_000_000 => format!("{}M", n / 1_000_000),
        n if n >= 1_000 => format!("{}k", n / 1_000),
        n => n.to_string(),
    };
    let price = |entry: &Entry| {
        entry
            .price
            .map(|price| format!("${:.2}/${:.2}", price.input, price.output))
            .unwrap_or_default()
    };
    let widest = |column: &dyn Fn(&Entry) -> String| {
        entries
            .iter()
            .map(|entry| column(entry).chars().count())
            .max()
            .unwrap_or(0)
    };
    let (pw, cw, rw) = (
        widest(&|entry| entry.provider.clone()).max("provider".len()),
        widest(&context).max("context".len()),
        widest(&price).max("$ in/out per 1M".len()),
    );
    let order = if compaction.is_empty() { "" } else { "  ⟲  " };
    let header = format!(
        "{:<pw$}  {:>cw$}  {:<rw$}  ✻ ▣{order}",
        "provider", "context", "$ in/out per 1M"
    );
    let labels = entries
        .iter()
        .map(|entry| {
            let thinks = if entry.efforts.is_empty() { ' ' } else { '✻' };
            let sees = if entry.vision { '▣' } else { ' ' };
            let order = match compaction.iter().position(|key| *key == entry.key()) {
                Some(at) => format!("  ⟲{:<2}", at + 1),
                None if compaction.is_empty() => String::new(),
                None => "     ".into(),
            };
            format!(
                "{}\t{:<pw$}  {:>cw$}  {:<rw$}  {thinks} {sees}{order}",
                entry.name,
                entry.provider,
                context(entry),
                price(entry)
            )
        })
        .collect();
    (labels, header)
}

/// What a subagent is called on screen: the parent's title for it, else the
/// start of its task (agents saved before titles existed).
fn agent_title(info: &AgentInfo) -> String {
    if info.title.trim().is_empty() {
        one_line(&info.task)
    } else {
        one_line(&info.title)
    }
}

/// Shift a laid-out frame `margin` cells right: its rows, click cursors and
/// scrollbars. The popup is centered by the clients, so it stays.
fn center(frame: &mut Frame, margin: usize) {
    frame.column = frame.column.start + margin..frame.column.end + margin;
    if margin == 0 {
        return;
    }
    let pad = run(" ".repeat(margin), layout::TEXT);
    for row in frame.rows.iter_mut().chain(frame.above.iter_mut()) {
        row.insert(0, pad.clone());
    }
    for zones in &mut frame.cursors {
        for (range, _) in zones.iter_mut() {
            *range = range.start + margin..range.end + margin;
        }
    }
    for bar in &mut frame.bars {
        bar.col += margin;
    }
    for shown in &mut frame.pictures {
        shown.picture.col += margin;
    }
    for card in &mut frame.cards {
        card.cols = card.cols.start + margin..card.cols.end + margin;
    }
}

/// `row` with a message's clock in the free space left of the column,
/// two cells clear of the text: None when the window has no room for it.
fn with_clock(row: &[layout::Run], margin: usize, text: &str, fade: f32) -> Option<layout::Row> {
    let width = text.chars().count();
    if margin < width + 2 {
        return None;
    }
    // It fades with the transcript (a session switch, a rewind).
    let mut probe = vec![run(text, layout::DIM)];
    motion::fade(&mut probe, NIGHT.bg, f64::from(fade));
    let paint = probe[0].paint;
    Some(layout::place(row, margin - width - 2, text, paint))
}

/// A card's rows: one per line, a line holding newlines (a goal written
/// over several, say) broken into one row each, and a trailing break
/// dropped. A card is a stack of rows, so what a plugin wrote as one string
/// with breaks in it would otherwise draw past its box.
fn card_rows(lines: &[String]) -> Vec<String> {
    let mut rows: Vec<String> = Vec::new();
    for line in lines {
        for row in line.split('\n') {
            rows.push(row.trim_end_matches('\r').to_string());
        }
    }
    while rows.len() > 1 && rows.last().is_some_and(String::is_empty) {
        rows.pop();
    }
    rows
}

/// First line, at most 60 characters.
fn one_line(text: &str) -> String {
    let line = text
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or_default()
        .trim();
    let mut out: String = line.chars().take(60).collect();
    if line.chars().count() > 60 {
        out.push('…');
    }
    out
}

/// Percent of the prompt tokens read from the provider's cache.
fn cached_share(usage: &Usage) -> Option<f64> {
    (usage.input > 0).then_some(100.0 * usage.cache_read as f64 / usage.input as f64)
}

/// Text in at most cells display cells, with an ellipsis when cut.
fn clip_text(text: &str, cells: usize) -> String {
    if text.width() <= cells {
        return text.to_string();
    }
    if cells == 0 {
        return String::new();
    }
    let mut out = layout::clip(text, cells.saturating_sub(1));
    out.push('…');
    out
}

/// The live working rows, kept inside width. Every live detail stays on
/// screen: when the details do not fit beside the leading word, they wrap
/// onto indented continuation rows instead of being dropped. The one-row
/// decision uses the longest spinner word, so rotating words never reflow
/// the tail.
fn working_rows(
    word: &str,
    elapsed: f64,
    written: u64,
    reused: Option<f64>,
    quiet: Option<&str>,
    width: usize,
) -> Vec<Row> {
    let lead = format!("✻ {word}… ");
    let mut details = vec![format!("{elapsed:.0}s")];
    if written > 0 {
        details.push(format!("{written} tokens written"));
    }
    if let Some(share) = reused.filter(|share| *share >= 1.0) {
        details.push(format!("{share:.0}% reused"));
    }
    if let Some(quiet) = quiet {
        details.push(quiet.to_string());
    }
    details.push("esc to stop".into());
    let body = format!("({})", details.join(" · "));
    let longest = crate::SPINNER
        .iter()
        .map(|word| word.width())
        .max()
        .unwrap_or_else(|| word.width());
    if (longest + 4).saturating_add(body.width()) <= width {
        return vec![vec![run(lead, ACCENT), run(body, DIM)]];
    }
    let mut rows = vec![vec![run(clip_text(lead.trim_end(), width), ACCENT)]];
    let indent = "  ";
    let room = width.saturating_sub(indent.width());
    let mut line = String::new();
    for detail in details {
        if room == 0 {
            break;
        }
        let sep = if line.is_empty() { "" } else { " · " };
        if line.width() + sep.width() + detail.width() <= room {
            line.push_str(sep);
            line.push_str(&detail);
        } else {
            if !line.is_empty() {
                rows.push(vec![run(format!("{indent}{line}"), DIM)]);
                line.clear();
            }
            if detail.width() <= room {
                line.push_str(&detail);
            } else {
                rows.push(vec![run(
                    format!("{indent}{}", clip_text(&detail, room)),
                    DIM,
                )]);
            }
        }
    }
    if !line.is_empty() && room > 0 {
        rows.push(vec![run(format!("{indent}{line}"), DIM)]);
    }
    rows
}

/// The waiting-to-retry rows, kept inside width. Like the working rows,
/// the waiting notice and its elapsed/stop details wrap rather than vanish.
fn waiting_rows(waiting: &str, elapsed: f64, width: usize) -> Vec<Row> {
    let paint = Paint::fg(NIGHT.code);
    let details = [format!("{elapsed:.0}s"), "esc to stop".to_string()];
    let body = format!("({})", details.join(" · "));
    if waiting.width() + body.width() <= width {
        return vec![vec![run(waiting, paint), run(body, DIM)]];
    }
    let mut rows = vec![vec![run(clip_text(waiting, width), paint)]];
    let indent = "  ";
    let room = width.saturating_sub(indent.width());
    if room == 0 {
        return rows;
    }
    let mut line = String::new();
    for detail in details {
        let sep = if line.is_empty() { "" } else { " · " };
        if line.width() + sep.width() + detail.width() <= room {
            line.push_str(sep);
            line.push_str(&detail);
        } else {
            if !line.is_empty() {
                rows.push(vec![run(format!("{indent}{line}"), DIM)]);
                line.clear();
            }
            if detail.width() <= room {
                line.push_str(&detail);
            } else {
                rows.push(vec![run(
                    format!("{indent}{}", clip_text(&detail, room)),
                    DIM,
                )]);
            }
        }
    }
    if !line.is_empty() {
        rows.push(vec![run(format!("{indent}{line}"), DIM)]);
    }
    rows
}

/// A session as the lists show it.
struct SessionInfo {
    id: DocId,
    title: String,
    turns: usize,
    /// Last change (its file's modification time).
    used: Option<std::time::SystemTime>,
}

/// `/home/fox/x` → `--home-fox-x--`: a working directory's folder name for
/// its sessions (pi's scheme).
fn project_key(cwd: &std::path::Path) -> String {
    let path = cwd.to_string_lossy();
    format!(
        "--{}--",
        path.trim_start_matches('/').replace(['/', '\\', ':'], "-")
    )
}

/// A path-, git-ref-, and lane-safe project identifier that stays distinct even
/// when two project folders share a basename.
fn project_tag(project: &std::path::Path) -> String {
    let raw = project
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("project");
    let clean: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in project.as_os_str().as_encoded_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{clean}-{hash:016x}")
}

/// `untitled-12`: the name a session has until it gets a real one.
fn is_default_title(title: &str) -> bool {
    title
        .strip_prefix("untitled-")
        .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
}

/// Prompts in a stored body (a prompt is a run of `❯ ` lines).
fn count_turns(body: &str) -> usize {
    let mut turns = 0;
    let mut inside = false;
    for line in body.lines() {
        let user = line.starts_with(crate::USER);
        if user && !inside {
            turns += 1;
        }
        inside = user;
    }
    turns
}

/// A name from a body's first prompt (or its first image, for an image
/// with no words).
fn first_prompt(body: &str) -> Option<String> {
    let lines: Vec<&str> = body.lines().collect();
    let start = lines
        .iter()
        .position(|line| line.starts_with(crate::USER))?;
    let prompt: Vec<&str> = lines[start..]
        .iter()
        .map_while(|line| line.strip_prefix(crate::USER))
        .collect();
    let image = lines[start + prompt.len()..]
        .iter()
        .map_while(|line| line.strip_prefix(crate::IMAGE))
        .next()
        .map(|line| short_name(line.split('\t').next().unwrap_or_default()));
    // Image tokens say nothing about what the session is for.
    let mut text = prompt.join("\n");
    for (range, _) in shroom_harness::ai::image::tokens(&text).into_iter().rev() {
        text.replace_range(range, "");
    }
    title_from(text.trim(), image.as_deref())
}

/// A session name from a prompt: its first line, spaces collapsed, at most
/// 48 characters cut at a word.
fn title_from(prompt: &str, image: Option<&str>) -> Option<String> {
    let line = prompt.lines().map(str::trim).find(|line| !line.is_empty());
    let text = match (line, image) {
        (Some(line), _) => line.split_whitespace().collect::<Vec<_>>().join(" "),
        (None, Some(image)) => format!("image: {image}"),
        (None, None) => return None,
    };
    Some(short_title(&text, 48))
}

/// `text` in at most `max` characters, cut at a word, with …
fn short_title(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let cut: String = text.chars().take(max.saturating_sub(1)).collect();
    let cut = match cut.rfind(' ') {
        Some(at) if at > cut.len() / 2 => &cut[..at],
        _ => cut.as_str(),
    };
    format!("{}…", cut.trim_end_matches([' ', ',', '.', ';', ':', '-']))
}

/// `now`, `5m ago`, `3h ago`, `yesterday`, `4d ago`, `2w ago`, `3mo ago`.
fn ago(then: std::time::SystemTime, now: std::time::SystemTime) -> String {
    let secs = now.duration_since(then).map_or(0, |gap| gap.as_secs());
    match secs {
        0..60 => "now".into(),
        60..3_600 => format!("{}m ago", secs / 60),
        3_600..86_400 => format!("{}h ago", secs / 3_600),
        86_400..172_800 => "yesterday".into(),
        172_800..1_209_600 => format!("{}d ago", secs / 86_400),
        1_209_600..5_184_000 => format!("{}w ago", secs / 604_800),
        5_184_000..31_536_000 => format!("{}mo ago", secs / 2_592_000),
        _ => format!("{}y ago", secs / 31_536_000),
    }
}

/// The file name of an image's source (its full path in labels is long).
fn short_name(name: &str) -> String {
    std::path::Path::new(name)
        .file_name()
        .map_or_else(|| name.to_string(), |n| n.to_string_lossy().into_owned())
}

/// Image files named in pasted text: one path per line (file managers and
/// terminals paste dropped files as paths or file:// URIs). Only when every
/// line is such a file, so pasting prose that mentions a path stays text.
fn image_paths(text: &str) -> Vec<PathBuf> {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let paths: Vec<PathBuf> = lines
        .iter()
        .map(|line| {
            let line = line.trim_matches(['\'', '"']);
            let line = line.strip_prefix("file://").unwrap_or(line);
            PathBuf::from(percent_decode(&line.replace("\\ ", " ")))
        })
        .filter(|path| is_image_path(path) && path.is_file())
        .collect();
    if !lines.is_empty() && paths.len() == lines.len() {
        paths
    } else {
        Vec::new()
    }
}

/// `@path` words in a prompt that name image files (relative to `cwd`).
fn mentioned_images(prompt: &str, cwd: &std::path::Path) -> Vec<PathBuf> {
    prompt
        .split_whitespace()
        .filter_map(|word| word.strip_prefix('@'))
        .map(|word| word.trim_end_matches([',', '.', ';', ':', ')', '?', '!']))
        .map(|word| {
            let path = PathBuf::from(word);
            if path.is_absolute() {
                path
            } else {
                cwd.join(path)
            }
        })
        .filter(|path| is_image_path(path) && path.is_file())
        .collect()
}

fn is_image_path(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "gif" | "webp"
            )
        })
}

/// `%20` and friends in file:// URIs.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%'
            && at + 2 < bytes.len()
            && let Ok(byte) = u8::from_str_radix(&text[at + 1..at + 3], 16)
        {
            out.push(byte);
            at += 3;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Title of the transcript row while compaction runs.
const COMPACTING: &str = "compacting context…";

/// API keys entered in the app live in Mycelium state (`keys` as a JSON
/// object) and go into the environment, where every provider reads its key;
/// a key already set in the environment wins.
fn keys_map(app: &shroom_mesh::AppStore) -> HashMap<String, String> {
    app.get("keys")
        .and_then(|text| serde_json::from_str::<HashMap<String, String>>(&text).ok())
        .unwrap_or_default()
}

fn load_keys(app: &shroom_mesh::AppStore) {
    for (name, value) in keys_map(app) {
        let set = std::env::var_os(&name).is_some_and(|old| !old.is_empty());
        if !name.is_empty() && !value.is_empty() && !set {
            // SAFETY: called while the app starts or a remote state update
            // lands; workers read provider keys when a run starts.
            unsafe { std::env::set_var(&name, value) };
        }
    }
}

/// Keep `name=value` in Mycelium state and set it for this run.
fn save_key(app: &shroom_mesh::AppStore, name: &str, value: &str) -> Result<(), String> {
    let mut keys = keys_map(app);
    keys.insert(name.to_string(), value.to_string());
    let text = serde_json::to_string(&keys).map_err(|err| err.to_string())?;
    app.set_checked("keys", &text)?;
    // SAFETY: the UI thread sets it between runs; the worker only reads keys
    // when the next run starts.
    unsafe { std::env::set_var(name, value) };
    Ok(())
}

/// One-time import of legacy app files into Mycelium state, removing each
/// old file only after its value is durably saved. Existing Mycelium values
/// win. Legacy `images/` stay on disk (old transcripts point at them) and
/// the old global `sessions/` logs are left alone: nothing reads them.
fn migrate_app_files(app: &shroom_mesh::AppStore, dir: &std::path::Path) {
    let _ = std::fs::remove_file(dir.join("mesh.json"));
    let import_text = |file: &str, key: &str| {
        let path = dir.join(file);
        let Ok(text) = std::fs::read_to_string(&path) else {
            return;
        };
        if app.get(key).is_none() && app.set_checked(key, &text).is_err() {
            return; // keep the file for the next start
        }
        let _ = std::fs::remove_file(&path);
    };
    if let Ok(text) = std::fs::read_to_string(dir.join("keys.env")) {
        let mut saved = app.get("keys").is_some();
        if !saved {
            let mut keys = HashMap::new();
            for (name, value) in text.lines().filter_map(|line| line.split_once('=')) {
                keys.insert(name.trim().to_string(), value.trim().to_string());
            }
            if let Ok(json) = serde_json::to_string(&keys) {
                saved = app.set_checked("keys", &json).is_ok();
            }
        }
        if saved {
            let _ = std::fs::remove_file(dir.join("keys.env"));
        }
    }
    import_text("settings.json", "settings");
    import_text("limits.json", "limits");
    import_text("providers.json", "providers");
    import_text("models.json", "models");
    import_text("claude.json", "claude");
    for diagnostic in ["timing.log", "timing.log.1"] {
        let _ = std::fs::remove_file(dir.join(diagnostic));
    }

    let extensions = dir.join("extensions");
    if let Ok(entries) = std::fs::read_dir(&extensions) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if path.is_file() && name.ends_with(".wasm") {
                let key = format!("ext/{name}");
                let saved = app.get_bytes(&key).is_some()
                    || std::fs::read(&path)
                        .ok()
                        .is_some_and(|bytes| app.set_bytes_checked(&key, &bytes).is_ok());
                if saved {
                    let _ = std::fs::remove_file(&path);
                }
            } else if name == "state" && path.is_dir() {
                if let Ok(states) = std::fs::read_dir(&path) {
                    for state in states.flatten() {
                        let file = state.path();
                        let Some(stem) = file.file_stem().and_then(|s| s.to_str()) else {
                            continue;
                        };
                        let key = format!("ext-state/{stem}");
                        let saved = app.get(&key).is_some()
                            || std::fs::read_to_string(&file)
                                .ok()
                                .is_some_and(|text| app.set_checked(&key, &text).is_ok());
                        if saved {
                            let _ = std::fs::remove_file(&file);
                        }
                    }
                }
                let _ = std::fs::remove_dir(&path);
            }
        }
        let _ = std::fs::remove_dir(&extensions);
    }
}

/// Older builds copied every `images/` file into the app map, where each
/// write rewrote a whole-document snapshot (hundreds of MB). Put back any
/// missing file under `images/`, drop those keys in one edit, and compact
/// the map's history away.
fn release_state_images(app: &shroom_mesh::AppStore, dir: &std::path::Path) {
    let keys = app.keys_with_prefix("image/").unwrap_or_default();
    if keys.is_empty() {
        return;
    }
    let images = dir.join("images");
    let mut removable = Vec::new();
    for key in &keys {
        let Some(name) = key.strip_prefix("image/") else {
            continue;
        };
        if name.is_empty() || name.contains('/') || name.contains('\\') || name.starts_with('.') {
            continue;
        }
        let path = images.join(name);
        if !path.exists() {
            let Some(bytes) = app.get_bytes(key) else {
                continue;
            };
            if std::fs::create_dir_all(&images).is_err() || std::fs::write(&path, bytes).is_err() {
                continue;
            }
        }
        removable.push(key.clone());
    }
    if removable.is_empty() {
        return;
    }
    if app.remove_many(&removable).is_ok() {
        let _ = app.compact();
    }
}

/// Import legacy file-backed subagents into app state, removing each file
/// once its value is saved.
fn migrate_agents(app: &shroom_mesh::AppStore, project: &std::path::Path) {
    let tag = project_tag(project);
    let agents = project.join("agents");
    let Ok(scopes) = std::fs::read_dir(&agents) else {
        return;
    };
    for scope in scopes.flatten() {
        let scope_path = scope.path();
        if !scope_path.is_dir() {
            continue;
        }
        let Some(scope) = scope_path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Ok(entries) = std::fs::read_dir(&scope_path) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Some(id) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let key = format!("agent/{tag}#{scope}/{id}");
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            if app.get(&key).is_none() && app.set_checked(&key, &text).is_err() {
                continue;
            }
            let _ = std::fs::remove_file(&path);
        }
        let _ = std::fs::remove_dir(&scope_path);
    }
    let _ = std::fs::remove_dir(&agents);
}

/// Build the extension host from Mycelium state (wasm under `ext/<id>.wasm`,
/// saved plugin state under `ext-state/<id>`), with saves going back there.
fn ext_from_app(app: &shroom_mesh::AppStore) -> shroom_ext::Ext {
    use base64::Engine;
    let mut entries = Vec::new();
    let mut states = Vec::new();
    for key in app.keys_with_prefix("ext/").unwrap_or_default() {
        if let Some(name) = key.strip_prefix("ext/")
            && let Some(id) = name.strip_suffix(".wasm")
            && let Some(text) = app.get(&key)
            && let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(text)
        {
            entries.push((id.to_string(), bytes));
        }
    }
    for key in app.keys_with_prefix("ext-state/").unwrap_or_default() {
        if let Some(id) = key.strip_prefix("ext-state/")
            && let Some(value) = app.get(&key)
        {
            states.push((id.to_string(), value.into_bytes()));
        }
    }
    entries.sort();
    states.sort();
    let mut ext = shroom_ext::Ext::from_entries(entries, states);
    let sink_app = app.clone();
    ext.set_state_sink(Arc::new(move |id, state| {
        sink_app.set(&format!("ext-state/{id}"), &String::from_utf8_lossy(state));
    }));
    ext
}

/// `/home/fox/Project/x` → `~/Project/x`.
fn home_short(path: &std::path::Path) -> String {
    let text = path.display().to_string();
    match std::env::var("HOME") {
        Ok(home) if !home.is_empty() && text.starts_with(&home) => {
            format!("~{}", &text[home.len()..])
        }
        _ => text,
    }
}

/// The `✎` line under an answer: how many files the turn changed, then
/// the first few of them.
fn changes_line(changed: &[String]) -> String {
    const SHOWN: usize = 4;
    let count = match changed.len() {
        1 => "1 file changed".to_string(),
        n => format!("{n} files changed"),
    };
    let mut names: Vec<&str> = changed.iter().take(SHOWN).map(String::as_str).collect();
    let more = changed.len().saturating_sub(SHOWN);
    let more = if more > 0 {
        format!(" +{more} more")
    } else {
        String::new()
    };
    names.retain(|name| !name.contains('\t'));
    format!("{}{count}\t{}{more}\n", crate::CHANGES, names.join(", "))
}

/// Example tasks on the empty screen.
const STARTERS: [&str; 3] = [
    "Explain how this project is put together",
    "Find and fix a failing test",
    "Review my uncommitted changes",
];

/// 182400 → `182k`.
fn tokens(n: u64) -> String {
    match n {
        n if n >= 10_000 => format!("{}k", n / 1_000),
        n if n >= 1_000 => format!("{:.1}k", n as f64 / 1_000.0),
        n => n.to_string(),
    }
}

/// A model without a catalog entry yet (offline first start): the provider
/// from the key's prefix, DeepSeek otherwise.
fn fallback_model(key: &str) -> Model {
    // Any OpenAI-compatible endpoint: SHROOM_MODEL=http://host:port/v1/|model
    // with the key in SHROOM_KEY (local servers, fault tests).
    if let Some((base, id)) = key.split_once('|')
        && base.starts_with("http")
    {
        return Model::compatible(base, "SHROOM_KEY", id);
    }
    match key.split_once(['/', ':']) {
        Some(("anthropic", id)) => Model::anthropic(id),
        Some(("openai", id)) => Model::openai(id),
        Some((shroom_harness::ai::agy::PROVIDER, id)) => Model::agy(id),
        Some((_, id)) => Model::deepseek(id),
        None => Model::deepseek(key),
    }
}

/// A live answer, in arrival order.
#[derive(Clone, Debug)]
enum Segment {
    Thinking(String),
    Text(String),
    /// A message the user typed while the run worked; it joined the run
    /// (when, for its clock).
    User(String, std::time::SystemTime),
    /// Images the agent read: shown under the program that read them.
    Images(Vec<shroom_harness::ai::Image>),
    /// A one-line event (compaction, a subagent finishing): drawn like a
    /// program row, but tool calls never attach to it.
    Note {
        title: String,
        summary: String,
    },
    Program {
        title: String,
        /// Calls in start order, with when each started (for running ones).
        calls: Vec<(shroom_harness::js::Call, std::time::Instant)>,
        summary: Option<String>,
    },
    /// A subagent: drawn on its own rail, never like the main answer.
    /// `status`: `12s` while running, else `done · 2 turns` and the like;
    /// `activity` shows under it when it has no call to show.
    Agent {
        id: String,
        title: String,
        status: String,
        activity: String,
        calls: Vec<(shroom_harness::js::Call, std::time::Instant)>,
    },
}

fn field(text: &str) -> String {
    text.replace(['\t', '\n'], " ")
}

/// A job notification as the one-line row the user sees (the model gets
/// the whole text).
fn job_segment(note: &str) -> Segment {
    let tag = |name: &str| {
        let open = format!("<{name}>");
        let start = note.find(&open)? + open.len();
        let end = note[start..].find(&format!("</{name}>"))? + start;
        Some(note[start..end].trim().to_string())
    };
    Segment::Note {
        title: tag("summary").unwrap_or_else(|| "background job".into()),
        summary: tag("status").unwrap_or_default(),
    }
}

/// One call line of the stored body.
fn call_line(call: &shroom_harness::js::Call, started: std::time::Instant, output: bool) -> String {
    let (mark, info) = match (call.running, call.ok) {
        (true, _) => (
            "…",
            format!("running {:.0}s", started.elapsed().as_secs_f64()),
        ),
        (false, true) => ("✓", call.info.clone()),
        (false, false) => ("✗", call.info.clone()),
    };
    // Its output last: older bodies have no fifth field, and show none.
    let output = if !output || call.running || call.output.is_empty() {
        String::new()
    } else {
        format!("\t{}", crate::escape_output(&call.output))
    };
    format!(
        "{}{mark}\t{}\t{}\t{}{output}\n",
        crate::CALL,
        field(&call.verb),
        field(&call.target),
        field(&info)
    )
}

/// Any live call still running: its row shows elapsed seconds, so
/// the cached live layout refreshes once a second while one runs.
fn ticking(segments: &[Segment]) -> bool {
    segments.iter().any(|segment| {
        matches!(segment, Segment::Program { calls, .. }
            if calls.iter().any(|(call, _)| call.running))
    })
}

/// Segments in the stored-body format; the same parser and renderer draw
/// live runs and saved ones.
fn serialize(segments: &[Segment]) -> String {
    let mut out = String::new();
    for segment in segments {
        match segment {
            Segment::Agent {
                id,
                title,
                status,
                activity,
                calls,
            } => {
                out.push_str(&format!(
                    "{}{}\t{}\t{}\t{}\n",
                    crate::AGENT,
                    field(id),
                    field(title),
                    field(status),
                    field(activity)
                ));
                // A subagent's calls are its own; their output stays there.
                for (call, started) in calls {
                    out.push_str(&call_line(call, *started, false));
                }
            }
            Segment::Thinking(text) => {
                for line in text.trim().lines().filter(|line| !line.trim().is_empty()) {
                    out.push_str(&format!("{}{line}\n", crate::THINK));
                }
            }
            Segment::User(text, at) => {
                out.push_str(&crate::clock_line(*at));
                out.push_str(&crate::user_turn(text));
            }
            Segment::Images(images) => {
                for image in images {
                    out.push_str(&image_line(image));
                }
            }
            Segment::Note { title, summary } => out.push_str(&format!(
                "{}{}\t{}\n",
                crate::PROGRAM,
                field(title),
                field(summary)
            )),
            Segment::Text(text) => {
                let text = text.trim_matches('\n');
                if !text.trim().is_empty() {
                    out.push_str(text);
                    out.push('\n');
                }
            }
            Segment::Program {
                title,
                calls,
                summary,
            } => {
                let summary = summary.as_deref().unwrap_or_default();
                out.push_str(&format!(
                    "{}{}\t{}\n",
                    crate::PROGRAM,
                    field(title),
                    field(summary)
                ));
                for (call, started) in calls {
                    out.push_str(&call_line(call, *started, true));
                }
            }
        }
    }
    out
}

/// The row a compaction leaves. `trigger` says who asked for it: a run that
/// crossed the threshold, `/compact`, or the summary written while idle.
fn compaction_note(before: u64, after: u64, by: &str, trigger: &str) -> Segment {
    let what = match trigger {
        "manual" => "compacted on request",
        "idle" => "compacted while idle",
        _ => "context compacted",
    };
    Segment::Note {
        title: format!("{what} · {} → {} tokens", tokens(before), tokens(after)),
        summary: format!("by {by}"),
    }
}

/// A summary written while a session was idle, waiting for a turn that still
/// matches the conversation it was made from.
struct Precompacted {
    hash: u64,
    messages: Vec<Message>,
    before: u64,
    after: u64,
    by: String,
}

/// A cheap fingerprint of a conversation, to notice it moved: the summary
/// written while idle is only good for the exact messages it summarized.
fn conversation_hash(messages: &[Message]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for message in messages {
        serde_json::to_string(message)
            .unwrap_or_default()
            .hash(&mut hasher);
    }
    hasher.finish()
}

/// The session's stored transcript as model context (used when the exact
/// conversation is not in memory, e.g. after a restart). Answer text and
/// reasoning come back; tool logs stay out (they are summaries, not results).
// ponytail: sends the whole session every turn; trim old turns when chats
// outgrow the context window.
fn history(body: &[String]) -> Vec<Message> {
    use crate::Role;
    let mut messages: Vec<Message> = Vec::new();
    let (mut thinking, mut text) = (String::new(), String::new());
    let flush = |messages: &mut Vec<Message>, thinking: &mut String, text: &mut String| {
        let mut content = Vec::new();
        if !thinking.trim().is_empty() {
            content.push(Content::Thinking {
                signature: None,
                text: thinking.trim().to_string(),
            });
        }
        if !text.trim().is_empty() {
            content.push(Content::Text {
                text: text.trim().to_string(),
            });
        }
        if !content.is_empty() {
            messages.push(Message::assistant(content));
        }
        thinking.clear();
        text.clear();
    };
    let mut user = String::new();
    let mut shown: Vec<shroom_harness::ai::Image> = Vec::new();
    for line in crate::transcript(body) {
        match line.role {
            Role::User => {
                flush(&mut messages, &mut thinking, &mut text);
                user.push_str(&line.text);
                user.push('\n');
                continue;
            }
            // Images follow their prompt; they ride with it.
            Role::Image => {
                if let Some(image) = image_from_line(&line.text) {
                    shown.push(image);
                }
                continue;
            }
            Role::Thinking => {
                thinking.push_str(&line.text);
                thinking.push('\n');
            }
            Role::Assistant => {
                text.push_str(&line.text);
                text.push('\n');
            }
            // Logs and failure notes are for the user, not model context.
            Role::Program | Role::Call | Role::Fail | Role::Agent | Role::Changes => {}
        }
        if !user.is_empty() {
            let images = std::mem::take(&mut shown);
            messages.push(shroom_harness::ai::image::inline_message(
                user.trim(),
                images,
            ));
            user.clear();
        }
    }
    flush(&mut messages, &mut thinking, &mut text);
    if !user.trim().is_empty() || !shown.is_empty() {
        messages.push(shroom_harness::ai::image::inline_message(
            user.trim(),
            shown,
        ));
    }
    messages
}

/// The transcript line for an image sent with a prompt:
/// `name\tWxH\tmime\tpath[\tsaved original]` after the `▣ ` marker.
fn image_line(image: &shroom_harness::ai::Image) -> String {
    let file = image
        .file
        .as_ref()
        .map(|file| format!("\t{}", file.display()))
        .unwrap_or_default();
    format!(
        "{}{}\t{}×{}\t{}\t{}{file}\n",
        crate::IMAGE,
        field(&image.name),
        image.width,
        image.height,
        image.mime,
        image.path.display()
    )
}

/// The image an image line describes, if its file is still there.
fn image_from_line(text: &str) -> Option<shroom_harness::ai::Image> {
    let mut fields = text.split('\t');
    let name = fields.next()?.to_string();
    let (width, height) = fields.next()?.split_once('×')?;
    let mime = fields.next()?.to_string();
    let path = std::path::PathBuf::from(fields.next()?);
    let file = fields.next().map(std::path::PathBuf::from);
    use base64::Engine;
    let data = shroom_harness::ai::image::load_bytes(&path)
        .map(|bytes| base64::engine::general_purpose::STANDARD.encode(bytes))?;
    Some(shroom_harness::ai::Image {
        path,
        mime,
        width: width.parse().unwrap_or(0),
        height: height.parse().unwrap_or(0),
        original: None,
        name,
        file,
        data: Some(data),
    })
}

/// One line for the status bar: what happened and what to do, in words.
fn friendly_error(err: &AiError, model: &str, key_env: Option<&str>) -> String {
    // "deepseek/deepseek-flash" → deepseek; "http://host:1234/v1/|m" → host:1234.
    let provider = match model.split_once("://") {
        Some((_, rest)) => rest.split('/').next().unwrap_or(rest),
        None => model.split('/').next().unwrap_or(model),
    };
    let key = key_env.map(String::from).unwrap_or_else(|| {
        if model.contains("://") {
            "SHROOM_KEY".into()
        } else {
            format!("{}_API_KEY", provider.to_uppercase().replace('-', "_"))
        }
    });
    let detail: String = err.message.chars().take(90).collect();
    match err.kind {
        Kind::Auth => {
            let _ = key;
            if detail.to_lowercase().contains("expired") {
                format!(
                    "{provider} says this API key has expired · create a new one in the provider console and ctrl+k enters it · ctrl+l other model"
                )
            } else {
                format!(
                    "{provider} rejected the API key · ctrl+k enters a new key · ctrl+l other model"
                )
            }
        }
        Kind::Billing => {
            format!("{provider} account is out of credit · top up, or ctrl+l other model")
        }
        Kind::RateLimit => {
            if provider == "anthropic" && shroom_harness::ai::claude::active() {
                "your Claude plan is used up · enter retries · /usage shows when it resets"
                    .to_string()
            } else {
                format!("{provider} still rate limiting · wait a minute, enter retries")
            }
        }
        Kind::Overloaded => {
            format!("{provider} is overloaded right now · enter retries · ctrl+l other model")
        }
        Kind::Network | Kind::Stalled => {
            "network trouble talking to the model · enter retries".into()
        }
        Kind::Empty => {
            "the model kept answering with nothing · enter retries · ctrl+l other model".into()
        }
        Kind::NotFound => {
            format!("{provider} doesn't accept this model · ctrl+l pick another · {detail}")
        }
        Kind::Refused => {
            format!("{provider} refused this content · rephrase it, or ctrl+l other model")
        }
        Kind::Request if err.status == Some(404) || detail.contains("model") => {
            format!("{provider} doesn't accept this model · ctrl+l pick another · {detail}")
        }
        // Compaction absorbs overflows; reaching here means even the trimmed
        // history didn't fit (a tiny window or a huge system prompt).
        Kind::Overflow => {
            "this model's window is too small even after compacting · ctrl+l a bigger model".into()
        }
        Kind::Request => format!("{provider} refused the request · {detail}"),
        Kind::Cancelled => "stopped".into(),
        Kind::Other => format!("{detail} · enter retries"),
    }
}

/// Laid-out stored transcript, rebuilt only when it or the width changes.
/// A fingerprint of the whole body: hashing the cached body's bytes
/// inside a grown body proves the new one still starts with it, so the
/// cached layout is a true prefix the tail can splice onto; anything
/// else (a wholesale replace, a truncate) lays out whole.
#[cfg_attr(not(test), allow(dead_code))]
fn body_mark(body: &str) -> u64 {
    body_marks(body, body.len()).0
}

/// One pass, two fingerprints: the whole body's and its first upto
/// bytes'. The prefix shares the body's opening words, so snapshot
/// the hash after those words and fold the prefix's last partial
/// word into the snapshot, instead of re-reading the head.
/// Append one slow-frame line to timing.log in the data directory.
/// Temporary diagnostic, like the TUI loop one.
fn frame_timing(chat: &Chat, line: String) {
    let mut text = chat.app.get("timing").unwrap_or_default();
    if text.len() > 1 << 20 {
        text.clear();
    }
    text.push_str(&line);
    text.push('\n');
    chat.app.set("timing", &text);
}
fn body_marks(body: &str, upto: usize) -> (u64, u64) {
    const PRIME: u64 = 0x100000001b3;
    const TAIL: u64 = 0x9e3779b97f4a7c15;
    let bytes = body.as_bytes();
    let upto = upto.min(bytes.len());
    let words = upto / 8;
    let mut hash = 0xcbf29ce484222325u64;
    let mut prefix_hash = hash;
    let mut chunks = bytes.chunks_exact(8);
    for (index, chunk) in (&mut chunks).enumerate() {
        if index == words {
            prefix_hash = hash;
        }
        let word = u64::from_le_bytes(chunk.try_into().unwrap());
        hash = (hash ^ word).wrapping_mul(PRIME);
    }
    if words >= bytes.len() / 8 {
        prefix_hash = hash;
    }
    let mut full = hash;
    for &b in chunks.remainder() {
        full = (full ^ u64::from(b)).wrapping_mul(PRIME);
    }
    let full = full ^ (bytes.len() as u64).wrapping_mul(TAIL);
    let mut prefix = prefix_hash;
    for &b in &bytes[words * 8..upto] {
        prefix = (prefix ^ u64::from(b)).wrapping_mul(PRIME);
    }
    let prefix = prefix ^ (upto as u64).wrapping_mul(TAIL);
    (full, prefix)
}

#[cfg(test)]
mod mark_tests {
    use super::{body_mark, body_marks};

    #[test]
    fn marks_match_the_single_fingerprint() {
        let bodies = [
            "",
            "a",
            "1234567",
            "12345678",
            "123456789",
            "héllo wörld, longer than eight bytes",
        ];
        for body in bodies {
            for upto in 0..=body.len() {
                if !body.is_char_boundary(upto) {
                    continue;
                }
                let (full, prefix) = body_marks(body, upto);
                assert_eq!(full, body_mark(body));
                assert_eq!(prefix, body_mark(&body[..upto]));
            }
        }
        assert_eq!(body_marks("abc", 99), (body_mark("abc"), body_mark("abc")));
    }
}

/// The slice of a row-ordered index whose keys fall in lo..hi: every
/// Laid index is pushed as its rows are laid, so keys ascend and the
/// window is two binary searches, not a scan of the whole transcript.
/// With before, the one item just below lo rides along -- a picture
/// or panel starting above the window can still reach into it (the
/// indexes never overlap each other, so at most one can). Callers keep
/// their exact predicate; this only bounds the scan.
fn row_window<T>(
    items: &[T],
    lo: usize,
    hi: usize,
    before: bool,
    key: impl Fn(&T) -> usize,
) -> &[T] {
    let mut from = items.partition_point(|item| key(item) < lo);
    if before && from > 0 {
        from -= 1;
    }
    let to = items.partition_point(|item| key(item) < hi);
    &items[from..to.max(from)]
}

struct Cache {
    version: u64,
    width: usize,
    laid: Laid,
    has_code: bool,
    /// What the layout below was laid from, for splicing a grown tail onto
    /// it instead of re-laying the whole transcript: the session, its
    /// body's length and fingerprint, and the fold state's version.
    /// parsed_lines counts lines as the transcript parser sees them
    /// (clock and separator lines dropped), the space anchor keys live
    /// in; legacy is that parser's mode for the body, which an append
    /// can flip by adding the first marked prompt.
    doc: DocId,
    body_len: usize,
    head_mark: u64,
    parsed_lines: usize,
    legacy: bool,
    fold_version: u64,
    details: bool,
    /// The incremental parse behind the layout, as of the last whole
    /// line: raw_done input lines consumed and their parsed lines,
    /// plus the parser state to resume from, so a grown transcript
    /// parses only its new lines. (A partial last line is parsed for
    /// the frame but not counted: it may still grow.)
    raw_done: usize,
    parsed: Vec<crate::Line>,
    clock_at: Option<String>,
    prev_role: Option<crate::Role>,
    pending_blank: Option<crate::Line>,
}

/// The parsed lines of lines, resuming the cached parse when it still
/// applies: the caller checked the body's head fingerprint is
/// unchanged (intact), so the whole lines the cache consumed are
/// still the input's prefix and continuing its parser there lands on
/// the same lines as parsing whole. Returns the full lines, the
/// state at the last whole line (complete input lines), and how many
/// of the full lines were done by then; the cache keeps the parse
/// truncated there.
fn parsed_growth(
    cache: &mut Option<Cache>,
    lines: &[String],
    complete: usize,
    intact: bool,
    legacy: bool,
) -> (Vec<crate::Line>, crate::ParseState, usize) {
    let (mut parser, from) = match cache {
        Some(cache) if intact => {
            let from = cache.raw_done;
            (
                crate::TranscriptParser::resume(
                    legacy,
                    (
                        std::mem::take(&mut cache.clock_at),
                        cache.prev_role,
                        std::mem::take(&mut cache.pending_blank),
                    ),
                    std::mem::take(&mut cache.parsed),
                ),
                from,
            )
        }
        _ => (crate::TranscriptParser::new(legacy), 0),
    };
    for index in from..complete {
        parser.push(lines, index);
    }
    // Snapshot at the last whole line: a partial line past it may
    // still grow, so the cache resumes here, not at the body's end.
    let state = parser.state();
    let done = parser.out_len();
    for index in complete..lines.len() {
        parser.push(lines, index);
    }
    let (parsed, _) = parser.finish_and_state();
    (parsed, state, done)
}

/// One part of the bottom info line, after fitting to its room.
struct FittedPart {
    text: String,
    key: Option<char>,
}

/// Fit the info row's parts into `room` cells: session is shortened first,
/// then the model, then the thinking label, and every part keeps at least one
/// cell. Parts are (text, key) with key s/l/t for the clickable controls.
fn fit_parts(parts: &[(&str, &str)], room: usize) -> Vec<FittedPart> {
    let count = parts.len();
    if count == 0 || room == 0 {
        return Vec::new();
    }
    let separators = 3 * count.saturating_sub(1);
    let budget = room.saturating_sub(separators);
    if budget < count {
        let joined = parts
            .iter()
            .map(|(text, _)| *text)
            .collect::<Vec<_>>()
            .join(" · ");
        let text = clip_text(&joined, room);
        return if text.is_empty() {
            Vec::new()
        } else {
            vec![FittedPart { text, key: None }]
        };
    }
    let natural: Vec<usize> = parts.iter().map(|(text, _)| text.width()).collect();
    let mut min: Vec<usize> = parts
        .iter()
        .zip(&natural)
        .map(|((_, key), width)| {
            let want = match *key {
                "s" => 6,
                "l" => 8,
                "t" => 4,
                _ => 1,
            };
            want.min(*width).max(1)
        })
        .collect();
    while min.iter().sum::<usize>() > budget {
        let Some((index, _)) = min
            .iter()
            .enumerate()
            .filter(|(_, width)| **width > 1)
            .max_by_key(|(_, width)| **width)
        else {
            break;
        };
        min[index] -= 1;
    }
    let mut widths = natural;
    let mut total: usize = widths.iter().sum();
    // Shorten the flexible fields in order: session, then model, then effort.
    for index in 0..count {
        if total <= budget {
            break;
        }
        let cut = (total - budget).min(widths[index].saturating_sub(min[index]));
        widths[index] -= cut;
        total -= cut;
    }
    while total > budget {
        let Some((index, _)) = widths
            .iter()
            .enumerate()
            .filter(|(index, width)| **width > min[*index])
            .max_by_key(|(_, width)| **width)
        else {
            break;
        };
        widths[index] -= 1;
        total -= 1;
    }
    parts
        .iter()
        .zip(&widths)
        .map(|((text, key), width)| {
            let clipped = clip_text(text, *width);
            let key = if clipped.is_empty() {
                None
            } else {
                key.chars().next()
            };
            FittedPart { text: clipped, key }
        })
        .collect()
}

/// The session · model · thinking line with its context meter pinned right.
/// The context meter is never shortened away; the left fields shorten to fit.
fn info_row(
    session: &str,
    model: &str,
    effort: Option<&str>,
    context: Option<(f64, usize)>,
    width: usize,
) -> (Row, Vec<Zone>) {
    if width == 0 {
        return (Row::new(), Vec::new());
    }
    let context = context.map(|(share, cols)| {
        let pct = share * 100.0;
        let text = if cols >= 72 {
            format!("context {pct:.0}% used")
        } else if cols >= 36 {
            format!("context {pct:.0}%")
        } else {
            format!("ctx {pct:.0}%")
        };
        let paint = if share >= 0.90 {
            Paint::fg(NIGHT.error)
        } else if share >= 0.75 {
            Paint::fg(NIGHT.code)
        } else {
            DIM
        };
        (clip_text(&text, width), paint)
    });
    let context_width = context.as_ref().map_or(0, |(text, _)| text.width());
    let context_sep = 3 * usize::from(context_width > 0);
    let left_room = width.saturating_sub(context_width + context_sep);
    let mut parts: Vec<(&str, &str)> = vec![(session, "s")];
    if !model.is_empty() {
        parts.push((model, "l"));
    }
    if let Some(effort) = effort.filter(|effort| !effort.is_empty()) {
        parts.push((effort, "t"));
    }
    let fitted = fit_parts(&parts, left_room);
    let left_width: usize = fitted.iter().map(|part| part.text.width()).sum::<usize>()
        + 3 * fitted.len().saturating_sub(1);
    let total = left_width + 3 * usize::from(left_width > 0 && context_width > 0) + context_width;
    let pad = width.saturating_sub(total);
    let mut row = Vec::new();
    let mut zones = Vec::new();
    let mut at = pad;
    if pad > 0 {
        row.push(run(" ".repeat(pad), DIM));
    }
    for (index, part) in fitted.iter().enumerate() {
        if index > 0 {
            row.push(run(" · ", Paint::fg(NIGHT.muted)));
            at += 3;
        }
        let start = at;
        let part_width = part.text.width();
        if !part.text.is_empty() {
            let paint = if part.key == Some('s') {
                Paint::fg(NIGHT.dim).bold()
            } else {
                Paint::fg(NIGHT.muted)
            };
            row.push(run(part.text.clone(), paint));
            at += part_width;
            if let Some(key) = part.key {
                zones.push((
                    start..start + part_width,
                    Key::Char(key),
                    Mods {
                        ctrl: true,
                        ..Mods::default()
                    },
                ));
            }
        }
    }
    if let Some((text, paint)) = context {
        if left_width > 0 {
            row.push(run(" · ", Paint::fg(NIGHT.muted)));
        }
        row.push(run(text, paint));
    }
    let _ = at;
    (layout::slice(&row, 0..width), zones)
}

/// The hint row: whole hints only, at most the width; when even the first does
/// not fit, it is clipped with an ellipsis rather than leaving a blank row.
/// Key chords are brighter than their actions, so the row scans by keys.
fn hint_row(items: &[&str], width: usize) -> (Row, Vec<(Range<usize>, String)>) {
    let mut row: Row = Vec::new();
    let mut items_shown = Vec::new();
    let mut at = 0;
    for item in items.iter().filter(|item| !item.is_empty()) {
        let sep = if row.is_empty() { "" } else { " · " };
        let need = sep.width() + item.width();
        if at + need > width {
            break;
        }
        if !sep.is_empty() {
            row.push(run(sep, Paint::fg(NIGHT.muted)));
            at += sep.width();
        }
        let start = at;
        row.extend(hint_words(item));
        at += item.width();
        items_shown.push((start..at, (*item).to_string()));
    }
    if items_shown.is_empty() && width > 0 {
        if let Some(first) = items.iter().find(|item| !item.is_empty()) {
            let text = clip_text(first, width);
            if !text.is_empty() {
                let end = text.width();
                items_shown.push((0..end, (*first).to_string()));
                return (hint_words(&text), items_shown);
            }
        }
        return (Row::new(), items_shown);
    }
    (row, items_shown)
}

/// A hint's key chord and action, styled by their role. Instructions that
/// name no key stay one quiet run.
fn hint_words(item: &str) -> Row {
    let Some((key, action)) = item.split_once(' ') else {
        return vec![run(item.to_string(), DIM)];
    };
    let keyed = binding(item).is_some()
        || key.contains('+')
        || matches!(
            key,
            "enter" | "esc" | "tab" | "del" | "f1" | "f2" | "↑" | "↓" | "↑/↓" | "y"
        );
    if !keyed {
        return vec![run(item.to_string(), DIM)];
    }
    let mut row = vec![run(key.to_string(), Paint::fg(NIGHT.text).bold())];
    if !action.is_empty() {
        row.push(run(format!(" {action}"), DIM));
    }
    row
}

/// Lift a terminal composer row onto the input bar's surface and fill the
/// column, so chips and prompt rows read as one continuous field. Pixel
/// clients draw their own Material card around the same rows instead.
fn input_bar(row: &mut Row, cols: usize) {
    for part in row.iter_mut() {
        if part.paint.bg.is_none() {
            part.paint.bg = Some(NIGHT.surface);
        }
    }
    let fill = cols.saturating_sub(layout::width(row));
    if fill > 0 {
        row.push(run(
            " ".repeat(fill),
            Paint::fg(NIGHT.text).on(NIGHT.surface),
        ));
    }
}

/// What a click on a screen row does.
#[derive(Clone)]
enum Hit {
    /// A code panel's head: a click copies its code.
    Copy(layout::Copy),
    /// An image preview: a click opens the image.
    Open(PathBuf),
    /// A folded run of finished work: a click opens or closes it.
    Unfold(usize),
    /// A tool call's row or its output's gist: a click opens or folds its
    /// whole output.
    Output(usize),
    /// A queued steering message: a click drops it from the queue.
    Unqueue(String),
    /// A running job's dock row: a click opens its log, or on the × at its
    /// end, stops it.
    Job(String),
    /// A plugin panel row (the tasks tally above the box): a click runs the
    /// plugin command it carries, like typing a slash command.
    Panel(String),
    /// Column ranges that act like pressing a key (status hints).
    Zones(Vec<Zone>),
    /// Prompt row, index into `Chat::input_map`.
    Input(usize),
    /// A welcome screen's example task: a click puts it in the prompt.
    Starter(usize),
}

/// A hit whose element is its row's text: clicks past the text (the
/// empty cells to its right, or the margin outside the column) miss it.
/// Dock rows and images pad to the column and keep the full width.
fn span_hit(hit: &Hit) -> bool {
    matches!(
        hit,
        Hit::Copy(_) | Hit::Unfold(_) | Hit::Output(_) | Hit::Panel(_) | Hit::Starter(_)
    )
}

/// A clickable column range and the key it presses.
type Zone = (Range<usize>, Key, Mods);

/// What a dock row's click does: a job row opens its log, a plugin panel
/// row opens the plugin's card; anything else is read-only.
#[derive(Clone, Debug)]
enum DockLink {
    None,
    Job(String),
    Panel(String),
}

/// The job log dialog: whose job, and how far up from its newest line the
/// view is scrolled (0 follows it as it prints).
struct JobLog {
    jobs: Arc<shroom_harness::js::Jobs>,
    id: String,
    scroll: usize,
    /// Its pseudoterminal, when it is one: a screen parser fed the
    /// job's raw bytes as they arrive (see term_rows).
    term: std::sync::Mutex<TermView>,
}

/// A terminal job's screen state, kept between frames.
#[derive(Default)]
struct TermView {
    parser: Option<tui_term::vt100::Parser>,
    /// Bytes already fed to the parser.
    fed: usize,
    /// Size the parser (and its pty) were last set to.
    cols: u16,
    rows: u16,
}

/// The key a hint like `ctrl+p sessions` or `esc close` names, if any.
/// Instructions (`type to filter`, `click copy`, `↑/↓ move`) are not clickable.
fn binding(hint: &str) -> Option<(Key, Mods)> {
    let combo = hint.split_whitespace().next()?;
    let mut mods = Mods::default();
    let mut key = None;
    for part in combo.split('+') {
        match part {
            "ctrl" => mods.ctrl = true,
            "shift" => mods.shift = true,
            "alt" => mods.alt = true,
            "enter" => key = Some(Key::Enter),
            "esc" => key = Some(Key::Esc),
            "tab" => key = Some(Key::Tab),
            "del" => key = Some(Key::Delete),
            "f1" => key = Some(Key::F(1)),
            "f2" => key = Some(Key::F(2)),
            "↑" => key = Some(Key::PageUp),
            "↓" => key = Some(Key::PageDown),
            single if mods.ctrl && single.chars().count() == 1 => {
                key = single.chars().next().map(Key::Char)
            }
            _ => return None,
        }
    }
    Some((key?, mods))
}

/// A visible prompt row: text range and byte offset under each column.
struct InputSpot {
    screen_row: usize,
    start: usize,
    end: usize,
    cols: Vec<usize>,
}

/// Widest the content gets, in cells (the window's reading column too). On
/// a wider screen (ultrawide, a maximized terminal) it is a centered
/// column: lines stay readable, the eye never crosses the whole screen to
/// get from text to its status.
/// ponytail: a constant; make it a setting if someone wants it wider.
pub const COLUMN: usize = 84;

/// Prompt rows shown at most; more scroll inside the box.
/// How often the usage card asks again while it is on screen: the windows
/// move slowly, and a stray request costs nothing.
const USAGE_REFRESH: std::time::Duration = std::time::Duration::from_secs(60);

const INPUT_ROWS: usize = 6;
/// What the empty prompt suggests.
pub const PLACEHOLDER: &str = "Do anything…";
/// What the empty prompt suggests while an answer is in flight.
pub const STEER_PLACEHOLDER: &str = "Steer the running answer…";

/// Which list the picker popup is showing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pick {
    Sessions,
    Models,
    Commands,
    /// The name field of a session being renamed.
    Rename,
    /// This session's prompts, newest first: pick one to go back to.
    Rewind,
    /// Keys and symbols (f1).
    Help,
    /// The API key field for the current model's provider (ctrl+k).
    Key,
    /// What to restore of the prompt picked in [`Pick::Rewind`].
    RewindHow,
    /// The things that outlive a message: model, thinking, keys (`/settings`).
    Settings,
}

/// What a command palette entry does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Command {
    Sessions,
    NewSession,
    RenameSession,
    DeleteSession,
    Models,
    CompactionModels,
    NextEffort,
    Effort(Effort),
    ToggleThinking,
    CopyCode,
    Stop,
    Quit,
    Rewind,
    Usage,
    Compact,
    Help,
    Settings,
    ApiKey,
    ClaudeLogin,
    Sidebar,
    Density,
    Session(DocId),
    /// One of the commands a plugin offered, by its place in
    /// `Chat::plugin_commands`.
    Plugin(usize),
}

/// This app on the mesh: what it shares, and the thread that keeps it in
/// step with the other apps.
struct Sharing {
    link: shroom_mesh::Link,
    /// This device's name, the prefix of every session key it makes.
    device: String,
    /// The key each session has there, and back.
    keys: HashMap<DocId, String>,
    docs: HashMap<String, DocId>,
}

/// A long transcript is stored as chunks under `<id>.body.<n>`, with the
/// small `.doc` record saying how many. A streaming answer then rewrites
/// only its last chunk instead of the whole growing JSON document.
const DOC_CHUNK: usize = 64 * 1024;
/// Below this a document stays one JSON value, as before (and as older
/// installs wrote it).
const DOC_CHUNK_FROM: usize = 128 * 1024;

#[derive(serde::Serialize, serde::Deserialize)]
struct StoredDoc {
    id: DocId,
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    body_chunks: Option<usize>,
}

#[derive(Default)]
struct SavedDoc {
    chunked: bool,
    hashes: Vec<u64>,
}

fn doc_hash(text: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in text.bytes() {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn chunk_key(id: DocId, index: usize) -> String {
    format!("{id}.body.{index}")
}

fn doc_chunks(body: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    while start < body.len() {
        let mut end = (start + DOC_CHUNK).min(body.len());
        while end > start && !body.is_char_boundary(end) {
            end -= 1;
        }
        if end == start {
            break;
        }
        out.push(&body[start..end]);
        start = end;
    }
    out
}

fn read_stored_doc(
    store: &shroom_mesh::SessionStore,
    id: DocId,
) -> Result<Option<(shroom_core::Doc, SavedDoc)>, String> {
    let Some(text) = store.read_checked(id, Slot::Document)? else {
        return Ok(None);
    };
    let stored: StoredDoc = serde_json::from_str(&text).map_err(|err| err.to_string())?;
    let mut doc = shroom_core::Doc {
        id: stored.id,
        title: stored.title,
        body: stored.body,
    };
    let mut saved = SavedDoc::default();
    if let Some(count) = stored.body_chunks {
        doc.body.clear();
        let mut hashes = Vec::with_capacity(count);
        for index in 0..count {
            let chunk = store
                .read_key(&chunk_key(doc.id, index))
                .unwrap_or_default();
            hashes.push(doc_hash(&chunk));
            doc.body.push_str(&chunk);
        }
        saved.chunked = true;
        saved.hashes = hashes;
    }
    Ok(Some((doc, saved)))
}

fn remove_stored_doc(store: &shroom_mesh::SessionStore, id: DocId) -> Result<(), String> {
    if let Ok(Some(text)) = store.read_checked(id, Slot::Document)
        && let Ok(stored) = serde_json::from_str::<StoredDoc>(&text)
        && let Some(count) = stored.body_chunks
    {
        for index in 0..count {
            let _ = store.remove_key(&chunk_key(id, index));
        }
    }
    store.remove_checked(id, Slot::Document)
}

/// The client's document backend on mycelium: one slot per session document.
struct Docs {
    store: shroom_mesh::SessionStore,
    saved: HashMap<DocId, SavedDoc>,
}

impl Docs {
    fn new(store: shroom_mesh::SessionStore) -> Self {
        Self {
            store,
            saved: HashMap::new(),
        }
    }

    fn save(&mut self, doc: &shroom_core::Doc) -> Result<(), String> {
        let prev = self.saved.get(&doc.id);
        if doc.body.len() < DOC_CHUNK_FROM {
            let text = serde_json::to_string(doc).map_err(|err| err.to_string())?;
            self.store.write_checked(doc.id, Slot::Document, &text)?;
            if let Some(prev) = prev.filter(|prev| prev.chunked) {
                for index in 0..prev.hashes.len() {
                    let _ = self.store.remove_key(&chunk_key(doc.id, index));
                }
            }
            self.saved.insert(
                doc.id,
                SavedDoc {
                    chunked: false,
                    hashes: Vec::new(),
                },
            );
            return Ok(());
        }
        let chunks = doc_chunks(&doc.body);
        let hashes: Vec<u64> = chunks.iter().map(|chunk| doc_hash(chunk)).collect();
        let reusable = prev.filter(|prev| prev.chunked);
        for (index, chunk) in chunks.iter().enumerate() {
            let same = reusable.and_then(|prev| prev.hashes.get(index)) == Some(&hashes[index]);
            if !same {
                self.store.write_key(&chunk_key(doc.id, index), chunk)?;
            }
        }
        if let Some(prev) = reusable {
            for index in chunks.len()..prev.hashes.len() {
                let _ = self.store.remove_key(&chunk_key(doc.id, index));
            }
        }
        let stored = StoredDoc {
            id: doc.id,
            title: doc.title.clone(),
            body: String::new(),
            body_chunks: Some(chunks.len()),
        };
        let text = serde_json::to_string(&stored).map_err(|err| err.to_string())?;
        self.store.write_checked(doc.id, Slot::Document, &text)?;
        self.saved.insert(
            doc.id,
            SavedDoc {
                chunked: true,
                hashes,
            },
        );
        Ok(())
    }
}

impl shroom_client::Backend for Docs {
    fn exec(&mut self, effect: shroom_core::Effect) -> Vec<shroom_core::Event> {
        use shroom_core::{Effect, Event};
        match effect {
            Effect::Load => {
                let mut docs = Vec::new();
                for id in self.store.docs(Slot::Document) {
                    match read_stored_doc(&self.store, id) {
                        Ok(Some((doc, saved))) => {
                            self.saved.insert(id, saved);
                            docs.push(doc);
                        }
                        Ok(None) => {}
                        Err(err) => eprintln!("shroom: skipping document {id}: {err}"),
                    }
                }
                docs.sort_by_key(|doc: &shroom_core::Doc| doc.id);
                vec![Event::Loaded(docs)]
            }
            Effect::Save(doc) => match self.save(&doc) {
                Ok(()) => vec![Event::Saved(doc.id)],
                Err(err) => vec![Event::Failed(err)],
            },
            Effect::Drop(id) => {
                self.saved.remove(&id);
                match remove_stored_doc(&self.store, id) {
                    Ok(()) => vec![Event::Dropped(id)],
                    Err(err) => vec![Event::Failed(err)],
                }
            }
        }
    }
}

pub struct Chat {
    client: Client,
    worker: Worker,
    /// Learned context limits (shared with the worker), for the ctx meter.
    compactor: Arc<Compactor>,
    /// Share of the working context limit each session's conversation fills.
    context: HashMap<DocId, f64>,
    /// Steering queue of the run in flight.
    steer: Option<Inbox>,
    /// Every animated value (see `motion`), and what the last frame showed,
    /// to tell which state changed.
    motions: Motions,
    seen: Option<Seen>,
    seen_notice: Option<String>,
    /// The notice on show and since when, so a passing one can go.
    notice_since: Option<(String, std::time::Instant)>,
    /// alt+↑ walking the session's prompts: which one, of how many.
    recalled: Option<(usize, usize)>,
    /// The text being written before alt+↑ replaced it.
    draft: String,
    seen_pick: Option<(usize, String)>,
    /// The popup as last drawn open, shown while it closes.
    last_popup: Option<Popup>,
    /// The client draws in pixels: scroll by fractions of a row.
    pixels: bool,
    /// Latest state of each session's subagents, and what each did last.
    agents: HashMap<DocId, Vec<AgentInfo>>,
    agent_live: HashMap<(DocId, String), AgentLive>,
    editor: Editor,
    /// The answer in flight, and the session it belongs to.
    live: Vec<Segment>,
    live_doc: Option<DocId>,
    /// Other apps' runs in flight, as they last streamed them (and when).
    remote_live: HashMap<DocId, (String, std::time::Instant)>,
    /// Bumped when `remote_live` changes, for the live layout cache.
    remote_live_version: u64,
    /// The last live snapshot this app published: session, version, when.
    live_sent: Option<(DocId, u64, std::time::Instant)>,
    cancel: Option<CancellationToken>,
    /// The data directory: settings, keys, images, extensions.
    data_dir: PathBuf,
    /// This working directory's sessions, with their conversations,
    /// checkpoints and subagents (as in pi: sessions belong to a folder).
    project: PathBuf,
    /// Where the conversations and the runs in flight are kept: mycelium
    /// maps on the app's durable local node.
    store: Arc<dyn Store>,
    /// The durable local mycelium node every project store shares.
    local: shroom_mesh::Local,
    /// The store's writer thread, started on its first write (see
    /// [`spawn_writer`]).
    writes: std::sync::OnceLock<Sender<Save>>,
    /// Store writes queued or being written, per session: reading one
    /// session's record waits for its own writes, never for another's fsync.
    pending_writes: Arc<std::sync::Mutex<HashMap<DocId, usize>>>,
    /// App-wide Mycelium state (settings, keys, extensions, images, model
    /// picks per mesh key), replicated by the mesh link when configured.
    app: shroom_mesh::AppStore,
    /// The mesh, when this app shares its sessions with others: the same
    /// session, open in another app, live.
    mesh: Option<Sharing>,
    /// Whether the mesh has been looked for (once).
    mesh_tried: bool,
    /// The real app opens itself as a Mycelium app on the tailnet; test
    /// chats stay local unless they set their own mesh.
    auto_mesh: bool,
    /// A mesh location chosen by a test, standing in for tailnet discovery.
    #[cfg(test)]
    test_mesh: Option<shroom_mesh::Where>,
    /// When this app last wrote each session (at dispatch): the picker's
    /// recency uses it until the async save lands and the file's own mtime
    /// catches up, so opening the list never waits for a fsync.
    used_at: HashMap<DocId, std::time::SystemTime>,
    /// Exact conversations (with tool calls and results) since this start,
    /// per session; sessions not here are rebuilt from their stored text.
    conversations: HashMap<DocId, Vec<Message>>,
    /// Model picks that arrived for a mesh session not materialized here yet.
    pending_models: HashMap<String, String>,
    /// Remote prompt IDs already accepted on this device (deduplication).
    handled_remote_prompts: std::collections::HashSet<String>,
    /// Remote prompts waiting for an in-flight turn on another session to end.
    pending_remote_prompts:
        std::collections::VecDeque<(DocId, String, Option<String>, Option<String>)>,
    /// True while creating the local document for a session another device
    /// announced, so the new document keeps that remote key instead of
    /// minting and announcing a key of its own.
    hearing_new: bool,
    /// Sessions that moved to another project under a new id (the target
    /// already had theirs), old id → new: messages from a run started
    /// before the move still name the old one.
    renamed: HashMap<DocId, DocId>,
    /// Project-scoped subagent keys launched from this window → current `DocId`.
    scope_docs: HashMap<String, DocId>,
    /// The last account usage read, when it was read, and whether the card
    /// is on screen.
    account: Option<shroom_harness::ai::usage::Usage>,
    /// When a reading last came back, and when one was last asked for
    /// (a failed ask waits the interval out too).
    account_read: Option<std::time::Instant>,
    account_at: Option<std::time::Instant>,
    /// A fetch is in flight: never two at once.
    account_asking: bool,
    account_shown: bool,
    /// Summaries written while a session was idle, keyed by the fingerprint of
    /// the conversation they were made from. Used by the next turn, else
    /// dropped.
    precompacted: HashMap<DocId, Precompacted>,
    usage: Usage,
    /// Usage of the latest model call alone, for the live spinner's cache share.
    call_usage: Usage,
    cost: f64,
    catalog: Catalog,
    catalogs: Receiver<Catalog>,
    settings: Settings,
    pick: Pick,
    /// Model keys behind the model picker's items (item id = index).
    model_keys: Vec<String>,
    /// Commands behind the palette's items (item id = index).
    commands: Vec<Command>,
    /// What the plugins add to the menu, as last asked.
    plugin_commands: Vec<shroom_core::PluginCommand>,
    /// The plugins, shared with the client's hooks and the agent thread.
    ext: shroom_ext::Shared,
    /// The run being started (or running) was started by a plugin.
    auto_run: bool,
    /// Runs plugins started in a row, per session (a run the user starts
    /// resets it).
    auto_runs: HashMap<DocId, usize>,
    /// The plugins' panel as last asked: for which session, when, what.
    /// Frames redraw often; plugins are asked a few times a second.
    panel: std::sync::Mutex<Option<(DocId, std::time::Instant, Vec<(String, Option<String>)>)>>,
    /// A card a plugin's command put on screen, closed with esc.
    dialog: Option<shroom_core::Dialog>,
    dialog_scroll: usize,
    /// The picker was opened by a `/` in the box, so running a command spends
    /// the slash instead of leaving it as draft text.
    slash: bool,
    /// A session waiting for `y` to be deleted.
    confirm: Option<DocId>,
    /// The model list was asked for before the catalog arrived.
    models_wanted: bool,
    /// Scrollbars under the pointer, by `Bar::id`.
    bars_hovered: [bool; 3],
    /// The prompt picked to rewind to (index into the session's marks).
    rewind_at: Option<usize>,
    /// When esc was last pressed on an empty box (twice opens rewind).
    last_esc: Option<std::time::Instant>,
    /// When ctrl+c last cleared the box: a second one soon after quits.
    last_ctrl_c: Option<std::time::Instant>,
    /// The transcript changed in place (a rewind): fade it in as a whole.
    refade: bool,
    /// The provider refused the key: offer the key field (ctrl+k).
    key_wanted: bool,
    /// The key variable the open key field sets.
    entering_key: Option<String>,
    /// A Claude login waiting for its code (the key field takes it), and
    /// the token exchange in flight.
    claude_login: Option<Arc<shroom_harness::ai::claude::Login>>,
    claude_done: Option<Receiver<Result<(), String>>>,
    /// The last frame showed the welcome.
    was_welcome: bool,
    /// Column names of the model list.
    model_header: String,
    /// Widest the content column gets, in cells.
    column: usize,
    /// Columns of the whole window, last frame.
    window_cols: usize,
    /// Folded runs the user opened, per session (keyed by line index).
    /// Steps folded or opened by a click (true = open), per doc; what is not
    /// there follows ctrl+o.
    unfolded: HashMap<DocId, std::collections::HashMap<usize, bool>>,
    /// Tool calls whose whole output is open, per doc (by line index).
    outputs: HashMap<DocId, std::collections::HashSet<usize>>,
    /// The session being renamed, and whether to go back to the session
    /// list afterwards.
    renaming: Option<(DocId, bool)>,
    /// Wheel movement not yet a whole step, and the mode it belongs to.
    wheel_rest: f32,
    wheel_mode: Mode,
    /// Images waiting to go with the next prompt, by the number of their
    /// `[Image #N]` token in the box (chips above the input). One whose
    /// token was deleted is not sent.
    attached: Vec<(usize, shroom_harness::ai::Image)>,
    /// The number the next attached image's token takes.
    next_image: usize,
    /// Images being prepared off the UI thread; they join `attached`.
    preparing: Receiver<(usize, Result<shroom_harness::ai::Image, String>)>,
    prepare_tx: Sender<(usize, Result<shroom_harness::ai::Image, String>)>,
    /// Attachments queued and not yet back from preparation.
    pending_images: usize,
    /// One-shot message on the status row (errors, "copied"); next input clears it.
    notice: Option<String>,
    mode: Mode,
    picker: Picker,
    clock: Clock,
    /// Bumped on every transcript change so layout runs once per change.
    version: u64,
    /// Bumped whenever the fold state (open steps, open outputs, the
    /// details switch) changes: a cached layout is only reusable when
    /// this matches, spliced or not.
    fold_version: u64,
    cache: Option<Cache>,
    /// Layouts of sessions switched away from, kept so coming back lays
    /// out nothing (bounded; eviction just means a re-layout later).
    stash: HashMap<DocId, Cache>,
    /// Rows scrolled up from the bottom; limits as of the last frame.
    scroll: usize,
    /// Scrolling is a step, not a glide (a terminal has no pixels to spare).
    snap_scroll: bool,
    /// The client animates popups itself (the terminal's tachyonfx): hand
    /// them over whole and open, and gone the moment they close.
    popup_fx: bool,
    pin: Option<Pin>,
    folding: Option<Folding>,
    max_scroll: usize,
    viewport: usize,
    /// First visible prompt row when the prompt is taller than the box.
    input_top: usize,
    /// Client has a pointer: code headers show a "copy" target.
    mouse: bool,
    /// Click targets of the last frame, one per screen row.
    /// The running call's output tail (its last progress report): pinned
    /// rows above the dock while the call runs, gone when it lands.
    live_tail: Option<String>,
    hits: Vec<Option<Hit>>,
    /// Each screen row's rendered text width: a span hit ends there.
    hit_widths: Vec<usize>,
    input_map: Vec<InputSpot>,
    /// A drag that started in the prompt is selecting text.
    dragging: bool,
    /// Selected transcript text: (anchor, head) as (content row, cell).
    picked: Option<((usize, usize), (usize, usize))>,
    /// The mouse is selecting transcript text.
    picking: bool,
    /// The model and effort panel is open.
    effort_open: bool,
    /// Cells the window keeps beside the prompt text (its buttons).
    input_room: usize,
    /// Pointer-hover targets by the client's element id; the highlights
    /// fade toward them in `frame_at`.
    hover_targets: HashMap<u64, bool>,
    /// Screen row of the last frame the pointer is over, when it is one that
    /// does something on a click: a folded run or a code panel's head.
    hovered: Option<usize>,
    /// The row under the pointer itself (a code panel lights its button for
    /// the whole block, not only the head).
    pointer: Option<usize>,
    /// Its column in the content (margin taken): on a row's last cells, the
    /// pointer is on the × that cancels it.
    pointer_col: usize,
    /// The open job log, a dialog over everything.
    log: Option<JobLog>,
    /// Rows of every block that lights a head row under the pointer (a code
    /// panel its copy button, an opened step its ▾ header), and that row.
    lights: Vec<(std::ops::Range<usize>, usize)>,
    /// The window's Material components: state layers, ripples, shapes.
    controls: motion::Controls,
    /// Last frame's transcript: first content row shown, top padding rows,
    /// and the rows below the stored ones (the answer in flight).
    shown_from: (usize, usize),
    tail_rows: Vec<Row>,
    /// The in-flight answer's layout, keyed by a hash of its serialized
    /// text: between token batches (a tool running, a pause) the text is
    /// unchanged and re-laying it every frame would just spin. A changed
    /// text lays out fresh; a fold in flight bypasses the cache entirely
    /// (its rows are spliced in place).
    live_cache: Option<((bool, u64, usize, u64), usize, u64, Laid)>,
    /// Bumped wherever live changes (apply, the launch paths): the live
    /// cache key, so a frame never re-serializes and re-hashes the run.
    live_version: u64,
    /// A model call failed transiently: (what, when the retry starts).
    retrying: Option<(String, std::time::Instant)>,
    /// When the backend last sent anything, and which try is running: past
    /// a few seconds of silence the status row says so, instead of looking
    /// like a hang.
    last_data: std::time::Instant,
    attempt_no: u32,
    /// The last failed run, kept so Enter on an empty box continues it.
    failed: Option<DocId>,
    /// A drag that started on the transcript scrollbar.
    scrubbing: bool,
    /// Cells left of the content column in the last frame (wide screens).
    margin: usize,
    /// Grid size and transcript length of the last frame (scrollbar hits).
    cols: usize,
    total: usize,
}

impl Chat {
    /// Open the default data dir, with the sessions of the working directory.
    pub fn open() -> Self {
        let dir = shroom_harness::engine::Files::default_dir();
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let project = dir.join("projects").join(project_key(&cwd));
        let mut chat = Self::open_at(dir, project);
        chat.auto_mesh = true;
        chat
    }

    /// [`Chat::open`] on another data directory, sessions kept in it (tests).
    pub fn open_in(dir: PathBuf) -> Self {
        Self::open_at(dir.clone(), dir)
    }

    /// The same, with the conversations and runs in flight kept somewhere
    /// other than the files: a stream, or a store a test can look inside.
    pub fn open_with_store(dir: PathBuf, project: PathBuf, store: Arc<dyn Store>) -> Self {
        let mut chat = Self::open_at(dir, project);
        chat.store = store;
        chat
    }

    fn open_at(dir: PathBuf, project: PathBuf) -> Self {
        let local = shroom_mesh::Local::open(dir.join("mycelium"))
            .expect("shroom: could not open the local mycelium store");
        if local.local_get("device").is_none()
            && let Ok(name) = std::fs::read_to_string(dir.join("device"))
        {
            let name = name.trim();
            if !name.is_empty() {
                let _ = local.local_set("device", name);
            }
            let _ = std::fs::remove_file(dir.join("device"));
        }
        let app = local.app();
        release_state_images(&app, &dir);
        migrate_app_files(&app, &dir);
        migrate_agents(&app, &project);
        if let Err(err) = shroom_mesh::migrate_project(&local, &project) {
            eprintln!("shroom: could not migrate old session files: {err}");
        }
        let ext = shroom_ext::Shared::new(ext_from_app(&app));
        let hooks: Box<dyn shroom_core::Hooks> = Box::new(ext.clone());
        let session_store = local.store(&project);
        let mut client = Client::with_hooks(Docs::new(session_store.clone()), hooks);
        client.start();
        crate::highlight::warm();
        {
            let claude_load = app.clone();
            let claude_save = app.clone();
            shroom_harness::ai::claude::set_cloud_store(
                move || claude_load.get("claude"),
                move |text| claude_save.set_checked("claude", text).map(|_| ()),
            );
        }
        load_keys(&app);
        let settings = Settings::load(&app);
        let limits = app
            .get("limits")
            .and_then(|text| serde_json::from_str::<HashMap<String, u64>>(&text).ok())
            .unwrap_or_default();
        let limits_app = app.clone();
        let compactor = Arc::new(Compactor::with_state(limits, move |limits| {
            if let Ok(text) = serde_json::to_string_pretty(limits) {
                limits_app.set("limits", &text);
            }
        }));
        let (prepare_tx, preparing) = mpsc::channel();
        let mut chat = Self {
            client,
            worker: Worker::spawn(compactor.clone(), app.clone(), dir.join("images")),
            compactor,
            context: HashMap::new(),
            steer: None,
            motions: Motions::default(),
            snap_scroll: false,
            popup_fx: false,
            pin: None,
            folding: None,
            seen: None,
            seen_notice: None,
            notice_since: None,
            recalled: None,
            draft: String::new(),
            seen_pick: None,
            last_popup: None,
            pixels: false,
            agents: HashMap::new(),
            agent_live: HashMap::new(),
            live: Vec::new(),
            live_doc: None,
            remote_live: HashMap::new(),
            remote_live_version: 0,
            live_sent: None,
            cancel: None,
            used_at: HashMap::new(),
            conversations: HashMap::new(),
            pending_models: HashMap::new(),
            handled_remote_prompts: std::collections::HashSet::new(),
            pending_remote_prompts: std::collections::VecDeque::new(),
            hearing_new: false,
            renamed: HashMap::new(),
            scope_docs: HashMap::new(),
            mesh: None,
            mesh_tried: false,
            auto_mesh: false,
            #[cfg(test)]
            test_mesh: None,
            precompacted: HashMap::new(),
            account: None,
            account_read: None,
            account_at: None,
            account_asking: false,
            account_shown: false,
            data_dir: dir.clone(),
            store: Arc::new(session_store),
            local,
            app: app.clone(),
            writes: std::sync::OnceLock::new(),
            pending_writes: Arc::new(std::sync::Mutex::new(HashMap::new())),
            project,
            usage: Usage::default(),
            call_usage: Usage::default(),
            catalog: Catalog::default(),
            catalogs: catalog_feed(app.clone()),
            settings,
            pick: Pick::Sessions,
            model_keys: Vec::new(),
            commands: Vec::new(),
            plugin_commands: Vec::new(),
            ext,
            auto_run: false,
            auto_runs: HashMap::new(),
            panel: std::sync::Mutex::new(None),
            dialog: None,
            dialog_scroll: 0,
            slash: false,
            confirm: None,
            models_wanted: false,
            bars_hovered: [false; 3],
            rewind_at: None,
            last_esc: None,
            last_ctrl_c: None,
            refade: false,
            key_wanted: false,
            entering_key: None,
            claude_login: None,
            claude_done: None,
            was_welcome: false,
            model_header: String::new(),
            column: COLUMN,
            window_cols: 0,
            unfolded: HashMap::new(),
            outputs: HashMap::new(),
            renaming: None,
            wheel_rest: 0.0,
            wheel_mode: Mode::Chat,
            attached: Vec::new(),
            next_image: 0,
            preparing,
            prepare_tx,
            pending_images: 0,
            editor: Editor::default(),
            cost: 0.0,
            notice: None,
            mode: Mode::Chat,
            picker: Picker::default(),
            clock: Clock::default(),
            version: 0,
            fold_version: 0,
            cache: None,
            stash: HashMap::new(),
            scroll: 0,
            max_scroll: 0,
            viewport: 0,
            input_top: 0,
            mouse: false,
            live_tail: None,
            hits: Vec::new(),
            hit_widths: Vec::new(),
            input_map: Vec::new(),
            dragging: false,
            picked: None,
            picking: false,
            effort_open: false,
            input_room: 0,
            hover_targets: HashMap::new(),
            hovered: None,
            pointer: None,
            pointer_col: 0,
            log: None,
            lights: Vec::new(),
            controls: motion::Controls::default(),
            shown_from: (0, 0),
            tail_rows: Vec::new(),
            live_cache: None,
            live_version: 0,
            retrying: None,
            last_data: std::time::Instant::now(),
            attempt_no: 0,
            failed: None,
            scrubbing: false,
            cols: 0,
            margin: 0,
            total: 0,
        };
        chat.tidy_sessions();
        chat.recover_runs();
        chat
    }

    /// `SHROOM_PROMPT`: send this prompt at startup (screenshots, demos) into
    /// a fresh session: a restart into a used one would send it again.
    /// `SHROOM_OPEN=models|sessions|commands` opens that list instead.
    pub fn with_startup_prompt(mut self) -> Self {
        match std::env::var("SHROOM_OPEN").as_deref() {
            Ok("models") => self.open_models(),
            Ok("sessions") => self.open_picker(),
            Ok("commands") => self.open_palette(),
            Ok("effort") => self.toggle_effort_panel(),
            _ => {}
        }
        let fresh = self
            .client
            .app()
            .selected()
            .is_none_or(|doc| doc.body.trim().is_empty());
        if fresh
            && let Ok(prompt) = std::env::var("SHROOM_PROMPT")
            && !prompt.trim().is_empty()
        {
            self.paste(&prompt);
            self.send();
        }
        self
    }

    /// `--resume`: open the most recently used session of this directory
    /// instead of a fresh one (stays fresh when there is none).
    pub fn resumed(mut self) -> Self {
        let fresh = self.client.app().selected().map(|doc| doc.id);
        let last = self
            .sessions()
            .into_iter()
            .find(|session| Some(session.id) != fresh && session.turns > 0);
        if let Some(last) = last {
            self.open_session(last.id);
            if let Some(fresh) = fresh {
                self.dispatch(Action::Close(fresh));
            }
        }
        self
    }

    /// `--resume ID`: open that session (this one, after a restart) instead
    /// of the fresh one. A fresh one stays when the id is not on disk.
    pub fn session(mut self, id: DocId) -> Self {
        let fresh = self.client.app().selected().map(|doc| doc.id);
        if let Some(same) = self.sessions().into_iter().find(|session| session.id == id) {
            self.open_session(same.id);
            if let Some(fresh) = fresh.filter(|fresh| *fresh != same.id) {
                self.dispatch(Action::Close(fresh));
            }
        }
        self
    }

    /// The session on screen, to open it again after a restart.
    pub fn session_id(&self) -> Option<DocId> {
        self.client.app().selected().map(|doc| doc.id)
    }

    /// The process is about to be replaced (an exec runs no destructors):
    /// plugins write their state down so the new binary starts from it.
    pub fn flush(&mut self) {
        self.client.flush();

        self.flush_writes();
    }

    /// Nothing is running and nothing is half-typed: the moment a client may
    /// restart into a new binary without losing anything.
    pub fn settled(&self) -> bool {
        self.cancel.is_none()
            && !self.clock.generating()
            && self.pending_images == 0
            && self.placed().is_empty()
            && self.mode == Mode::Chat
            && self.editor.text().trim().is_empty()
    }

    /// Drop the viewed session's layout (and its stashed twin): the next
    /// frame lays it out again, spliced from what it can reuse.
    fn invalidate_layout(&mut self) {
        self.cache = None;
        self.stash.remove(&self.viewed_doc());
    }

    /// Pointer clients (gpui) call this once; enables click targets.
    pub fn with_mouse(mut self) -> Self {
        self.mouse = true;
        self.cache = None;
        self.stash.clear();
        self
    }

    /// Attach image bytes (a clipboard image): its `[Image #N]` token goes
    /// in at the caret, where the model will see the image; the image is
    /// prepared off the UI thread and shown as a chip above the prompt.
    pub fn attach_image(&mut self, bytes: Vec<u8>, name: &str) {
        let number = self.place_token();
        let (store, tx, name) = (
            self.image_store(),
            self.prepare_tx.clone(),
            name.to_string(),
        );
        self.pending_images += 1;
        thread::spawn(move || {
            let _ = tx.send((
                number,
                shroom_harness::ai::image::prepare_kept(&bytes, &name, &store),
            ));
        });
    }

    /// Attach an image file (dropped or pasted as a path): its token goes in
    /// at the caret, as for a clipboard image.
    pub fn attach_file(&mut self, path: PathBuf) {
        let number = self.place_token();
        let (store, tx) = (self.image_store(), self.prepare_tx.clone());
        self.pending_images += 1;
        thread::spawn(move || {
            let prepared = shroom_harness::ai::image::prepare_file(&path, &store).map_err(|why| {
                let name = path.file_name().map_or_else(
                    || path.display().to_string(),
                    |n| n.to_string_lossy().into_owned(),
                );
                format!("{name}: {why}")
            });
            let _ = tx.send((number, prepared));
        });
    }

    /// Type the next image's `[Image #N]` token at the caret, set off by
    /// spaces, and return its number.
    fn place_token(&mut self) -> usize {
        if self.attached.is_empty() && self.pending_images == 0 {
            self.next_image = 0;
        }
        self.next_image += 1;
        let number = self.next_image;
        let (text, at) = (self.editor.text(), self.editor.cursor());
        let at = self.editor.selection().map_or(at, |range| range.start);
        let before = text[..at]
            .chars()
            .next_back()
            .is_some_and(|c| !c.is_whitespace());
        let after = self.editor.selection().map_or(at, |range| range.end);
        let after = !text[after..].starts_with(char::is_whitespace);
        let token = format!(
            "{}[Image #{number}]{}",
            if before { " " } else { "" },
            if after { " " } else { "" }
        );
        self.editor.insert(&token);
        number
    }

    /// A prepared image is back: it waits for the prompt, or, if it could
    /// not be read, its token leaves the box.
    fn prepared(&mut self, number: usize, prepared: Result<shroom_harness::ai::Image, String>) {
        match prepared {
            Ok(image) => {
                self.attached.push((number, image));
            }
            Err(why) => {
                let token = format!("[Image #{number}]");
                if let Some(at) = self.editor.text().find(&token) {
                    let cursor = self.editor.cursor();
                    self.editor.move_to(at, false);
                    self.editor.move_to(at + token.len(), true);
                    self.editor.backspace(false);
                    let back = if cursor >= at + token.len() {
                        cursor - token.len()
                    } else {
                        cursor.min(at)
                    };
                    self.editor
                        .move_to(back.min(self.editor.text().len()), false);
                }
                self.notice = Some(format!("can't attach: {why}"));
            }
        }
    }

    /// The attached images whose token is still in the box, by number.
    fn placed(&self) -> Vec<&(usize, shroom_harness::ai::Image)> {
        let numbers: Vec<usize> = shroom_harness::ai::image::tokens(self.editor.text())
            .into_iter()
            .map(|(_, number)| number)
            .collect();
        let mut placed: Vec<_> = self
            .attached
            .iter()
            .filter(|(number, _)| numbers.contains(number))
            .collect();
        placed.sort_by_key(|(number, _)| *number);
        placed
    }

    /// Images waiting to go with the next prompt.
    pub fn attachments(&self) -> Vec<shroom_harness::ai::Image> {
        self.placed()
            .into_iter()
            .map(|(_, image)| image.clone())
            .collect()
    }

    /// `prompt` with its image tokens renumbered 1, 2, … in reading order,
    /// and the images in that order: what is sent, and what the transcript
    /// keeps. A token with no image stays as typed.
    fn placed_prompt(&self, prompt: &str) -> (String, Vec<shroom_harness::ai::Image>) {
        let mut images = Vec::new();
        let mut order: Vec<usize> = Vec::new();
        let mut text = String::with_capacity(prompt.len());
        let mut from = 0;
        for (range, number) in shroom_harness::ai::image::tokens(prompt) {
            let Some((_, image)) = self.attached.iter().find(|(n, _)| *n == number) else {
                continue;
            };
            let new = match order.iter().position(|n| *n == number) {
                Some(index) => index + 1,
                None => {
                    order.push(number);
                    images.push(image.clone());
                    order.len()
                }
            };
            text.push_str(&prompt[from..range.start]);
            text.push_str(&format!("[Image #{new}]"));
            from = range.end;
        }
        text.push_str(&prompt[from..]);
        (text, images)
    }

    /// Wait (up to `timeout`) until queued attachments are prepared; for
    /// tests and scripted clients.
    pub fn settle_attachments(&mut self, timeout: std::time::Duration) {
        let deadline = std::time::Instant::now() + timeout;
        while self.pending_images > 0 && std::time::Instant::now() < deadline {
            match self
                .preparing
                .recv_timeout(deadline - std::time::Instant::now())
            {
                Ok((number, prepared)) => {
                    self.pending_images -= 1;
                    self.prepared(number, prepared);
                }
                Err(_) => break,
            }
        }
    }

    fn image_store(&self) -> PathBuf {
        self.data_dir.join("images")
    }

    /// `▣ shot.png 1280×720   ▣ mock.jpg 900×600   ◌ preparing…` or None.
    fn chips(&self, width: usize) -> Option<Row> {
        let placed = self.placed();
        if placed.is_empty() && self.pending_images == 0 {
            return None;
        }
        let mut row = vec![run("  ", layout::TEXT)];
        for (number, image) in &placed {
            row.push(run(format!("▣ #{number} "), layout::IMAGE_INK));
            row.push(run(short_name(&image.name), layout::TEXT));
            row.push(run(format!(" {}×{}   ", image.width, image.height), DIM));
        }
        if self.pending_images > 0 {
            row.push(run("◌ preparing…", DIM));
        }
        // A model that can't see gets each image's size, format and path.
        if !placed.is_empty() && !self.sees_images() {
            row.push(run(
                "· this model can't see images: it gets size and path",
                Paint::fg(NIGHT.code),
            ));
        }
        Some(layout::slice(&row, 0..width))
    }

    /// Whether the chosen model takes images (unknown models: yes).
    fn sees_images(&self) -> bool {
        self.entry().is_none_or(|entry| entry.vision)
    }

    /// The project directory: where `@path` is resolved and the agent works.
    fn cwd(&self) -> PathBuf {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    }

    /// Where shroom keeps its data (clients store their own small settings).
    pub fn data_dir(&self) -> &std::path::Path {
        &self.data_dir
    }

    /// The pointer entered (`true`) or left a scrollbar (`Bar::id`): it
    /// expands while hovered, and collapses to a thin thumb otherwise.
    /// True when that changes anything (redraw).
    /// The effort levels the model offers (all five when it is unknown).
    fn effort_levels(&self) -> Vec<Effort> {
        match self.entry() {
            Some(entry) => entry.efforts.clone(),
            None => vec![
                Effort::Off,
                Effort::Low,
                Effort::Medium,
                Effort::High,
                Effort::XHigh,
                Effort::Max,
            ],
        }
    }

    /// Open or close the model and effort panel.
    pub fn toggle_effort_panel(&mut self) {
        self.effort_open = !self.effort_open && !self.effort_levels().is_empty();
    }

    pub fn effort_level_count(&self) -> usize {
        self.effort_levels().len()
    }

    pub fn effort_panel_open(&self) -> bool {
        self.effort_open
    }

    pub fn close_effort_panel(&mut self) {
        self.effort_open = false;
    }

    /// Pick effort level `index` of the model's ladder.
    pub fn set_effort_at(&mut self, index: usize) {
        let levels = self.effort_levels();
        if let Some(effort) = levels.get(index.min(levels.len().saturating_sub(1)))
            && self.effort() != Some(*effort)
        {
            self.settings.effort = Some(*effort);
            self.remember_model();
        }
    }

    /// Step the effort one level left (-1) or right (+1).
    fn step_effort(&mut self, by: isize) {
        let levels = self.effort_levels();
        let at = self
            .effort()
            .and_then(|effort| levels.iter().position(|level| *level == effort))
            .unwrap_or(0);
        self.set_effort_at(at.saturating_add_signed(by));
    }

    /// The pointer entered (or left) element `id`; its highlight fades.
    /// The pointer at a screen row of the last frame. Rows that do something
    /// on a click lean toward the accent while it is over them; returns
    /// whether the highlight changed, so a client redraws only then.
    pub fn hover_row(&mut self, row: usize, col: usize) -> bool {
        let before = self.look();
        self.pointer = Some(row);
        self.pointer_col = col.saturating_sub(self.margin);
        self.hovered = self.target_at(row, col);
        before != self.look()
    }

    /// What the hover paints: the lifted row, whether the pointer is on that
    /// row itself (false while it is on the rest of a code panel, which lifts
    /// the button without pointing at the head that copies), and whether it
    /// is on the × at the row's end.
    fn look(&self) -> (Option<usize>, bool, bool, Option<usize>) {
        let on = self.hovered.is_some() && self.pointer == self.hovered;
        (self.hovered, on, self.crossed(), self.zone_under())
    }

    /// The status control (a zone of the last frame) the pointer is on.
    fn zone_under(&self) -> Option<usize> {
        match self.hits.get(self.pointer?)? {
            Some(Hit::Zones(zones)) => zones
                .iter()
                .position(|(range, ..)| range.contains(&self.pointer_col)),
            _ => None,
        }
    }

    /// The pointer is on a hovered row's cancel button: the cells
    /// [`layout::CROSS`] wide at its end.
    fn crossed(&self) -> bool {
        self.hovered.is_some() && self.cols > 0 && self.pointer_col + layout::CROSS >= self.cols
    }

    /// The doc on screen: the one a click's folds belong to.
    fn viewed_doc(&self) -> DocId {
        self.client.app().selected().map_or(0, |doc| doc.id)
    }

    /// A step's fold: what a click set, else ctrl+o's switch.
    fn step_open(&self, doc: DocId, key: usize) -> bool {
        self.unfolded
            .get(&doc)
            .and_then(|steps| steps.get(&key))
            .copied()
            .unwrap_or(self.settings.details)
    }

    /// What a row of the last frame highlights: itself when a click there does
    /// something, the head of its code panel when it is inside one. A column
    /// beside the content column points at nothing: the margin is no row's.
    fn target_at(&self, row: usize, col: usize) -> Option<usize> {
        if self.mode != Mode::Chat || self.log.is_some() {
            return None;
        }
        if col < self.margin || col >= self.margin + self.cols {
            return None;
        }
        if let Some(hit) = self.hits.get(row).and_then(Option::as_ref)
            && matches!(
                hit,
                Hit::Copy(_)
                    | Hit::Unfold(_)
                    | Hit::Output(_)
                    | Hit::Unqueue(_)
                    | Hit::Job(_)
                    | Hit::Panel(_)
                    | Hit::Starter(_)
            )
            && (!span_hit(hit)
                || col - self.margin < self.hit_widths.get(row).copied().unwrap_or(0))
        {
            return Some(row);
        }
        self.lights
            .iter()
            .find(|(rows, _)| rows.contains(&row))
            .map(|(_, head)| *head)
    }

    /// The pointer left: no row is under it any more.
    pub fn unhover(&mut self) -> bool {
        let before = self.look();
        self.pointer = None;
        self.hovered = None;
        before != self.look()
    }

    pub fn hover(&mut self, id: u64, on: bool) {
        self.hover_targets.insert(id, on);
    }

    /// How highlighted element `id` is now, 0..1.
    pub fn hovered(&self, id: u64) -> f32 {
        self.motions.value(&Anim::Hover(id)).unwrap_or(0.0) as f32
    }

    /// Input reached the window's component `id` (hover, press, release).
    pub fn control(&mut self, id: u64, event: motion::ControlEvent) {
        self.controls.event(id, event);
    }

    /// Component `id` is no longer drawn: forget its states.
    pub fn forget_control(&mut self, id: u64) {
        self.controls.forget(&mut self.motions, id);
    }

    /// Component `id`'s animated look this frame, as `spec` says it is.
    pub fn control_look(&mut self, id: u64, spec: motion::ControlSpec) -> motion::ControlLook {
        self.controls.look(&mut self.motions, id, spec)
    }

    /// Text field `id`'s animated look this frame.
    pub fn field_look(&mut self, id: u64, spec: motion::FieldSpec) -> motion::FieldLook {
        self.controls.field(&mut self.motions, id, spec)
    }

    /// The composer holds text.
    pub fn input_populated(&self) -> bool {
        !self.editor.text().is_empty()
    }

    /// Cells beside the prompt text kept for the window's buttons.
    pub fn set_input_room(&mut self, cells: usize) {
        self.input_room = cells;
    }

    pub fn hover_bar(&mut self, id: usize, on: bool) -> bool {
        match self.bars_hovered.get_mut(id) {
            Some(hovered) if *hovered != on => {
                *hovered = on;
                true
            }
            _ => false,
        }
    }

    /// `bar` with how open it is: springing toward expanded while hovered
    /// (or dragged), toward collapsed otherwise.
    fn open_bar(&mut self, mut bar: layout::Bar) -> layout::Bar {
        let dragged = bar.id == layout::TRANSCRIPT_BAR && self.scrubbing;
        let target = f64::from(u8::from(self.bars_hovered[bar.id] || dragged));
        let open = self
            .motions
            .ease(Anim::Bar(bar.id), target, Ease::HOVER_FADE);
        bar.open = (open.clamp(0.0, 1.0) * 1000.0).round() as u16;
        bar
    }

    /// Pixel clients call this: the transcript scrolls by fractions of a row.
    pub fn with_pixels(mut self) -> Self {
        self.pixels = true;
        self
    }

    /// Scroll by whole rows at once, with no glide (a terminal redraws the
    /// grid, so a glide is a dozen frames of the same rows moving).
    pub fn with_snap_scroll(mut self) -> Self {
        self.snap_scroll = true;
        self
    }

    /// The client opens and closes popups with its own effects: frames carry
    /// a popup exactly while it is open, fully drawn (`open` is 1).
    pub fn with_popup_fx(mut self) -> Self {
        self.popup_fx = true;
        self
    }

    /// Snap instead of animating (tests, or a user who asked for it).
    pub fn with_reduced_motion(mut self, reduced: bool) -> Self {
        self.motions.reduced = reduced;
        self
    }

    /// True while something moves or an answer is in flight: clients redraw
    /// every [`Chat::frame_interval`] then.
    pub fn animating(&self) -> bool {
        self.clock.generating()
            || self.motions.active()
            || self.controls.busy()
            || self.jobs_busy()
            // A log dialog follows a job as it prints.
            || self.log.is_some()
    }

    /// A background job of the viewed session is still going: its clock in the
    /// dock keeps the frames coming while nothing else moves.
    fn jobs_busy(&self) -> bool {
        self.client
            .app()
            .selected()
            .and_then(|doc| self.jobs(doc.id))
            .is_some_and(|jobs| jobs.busy())
    }

    /// How soon the next frame is due: one display frame while something
    /// moves, a slow tick otherwise.
    pub fn frame_interval(&self) -> std::time::Duration {
        if self.motions.active() || self.controls.busy() {
            motion::FAST
        } else {
            motion::SLOW
        }
    }

    /// A passing notice goes after a while: a done (`✓`) or a nudge after
    /// [`NOTICE_SHORT`], anything else after [`NOTICE_LONG`]; an update
    /// waiting for a quiet moment stays. Returns whether one went.
    fn expire_notice(&mut self, now: std::time::Instant) -> bool {
        let Some(notice) = self.notice.clone() else {
            self.notice_since = None;
            return false;
        };
        let since = match &self.notice_since {
            Some((shown, since)) if *shown == notice => *since,
            _ => {
                self.notice_since = Some((notice, now));
                return false;
            }
        };
        let life = if notice.starts_with("update ready") {
            return false;
        } else if notice.starts_with('✓') || notice.contains("again to quit") {
            NOTICE_SHORT
        } else {
            NOTICE_LONG
        };
        if now.duration_since(since) < life {
            return false;
        }
        self.notice = None;
        self.notice_since = None;
        true
    }

    /// The viewed session's name, for a window or terminal title.
    pub fn title(&self) -> Option<String> {
        self.client
            .app()
            .selected()
            .map(|doc| short_title(&doc.title, 48))
    }

    /// The model is answering (in any session).
    pub fn answering(&self) -> bool {
        self.clock.generating()
    }

    /// The corner card's close button: hide it until `/usage` again.
    pub fn close_widget(&mut self) {
        if std::mem::take(&mut self.account_shown) {
            self.notice = Some("usage hidden · /usage shows it again".into());
        }
    }

    /// The pointer is over popup item `index` (a match index from
    /// [`Popup::items`]): it becomes the highlighted one. Returns whether
    /// that changed.
    pub fn hover_item(&mut self, index: usize) -> bool {
        if self.mode != Mode::Picker || self.picker.index() == index {
            return false;
        }
        self.confirm = None;
        self.picker.select(index);
        true
    }

    /// Show a one-shot message, e.g. when the client's clipboard write failed.
    /// The window's Material density scale: 0, -1 or -2 (`/density`).
    pub fn density(&self) -> i8 {
        self.settings.density
    }

    pub fn notice(&mut self, text: impl Into<String>) {
        self.notice = Some(text.into());
    }

    /// Selected prompt text, for the primary selection on Linux.
    pub fn selected_text(&self) -> Option<String> {
        self.editor
            .selected()
            .map(String::from)
            .or_else(|| self.picked_text())
    }

    /// Content rows of the transcript: the stored layout, then the tail.
    fn content_row(&self, index: usize) -> Option<Row> {
        let stored = self
            .cache
            .as_ref()
            .map_or(&[][..], |cache| &cache.laid.rows[..]);
        match stored.get(index) {
            Some(row) => Some(row.clone()),
            None => {
                let gap = usize::from(!stored.is_empty() && !self.tail_rows.is_empty());
                index
                    .checked_sub(stored.len() + gap)
                    .and_then(|at| self.tail_rows.get(at).cloned())
                    .or_else(|| (gap == 1 && index == stored.len()).then(Row::new))
            }
        }
    }

    /// The selection in reading order, None when empty.
    fn picked_span(&self) -> Option<((usize, usize), (usize, usize))> {
        let (a, b) = self.picked?;
        let (from, to) = if a <= b { (a, b) } else { (b, a) };
        (from != to).then_some((from, to))
    }

    /// Selected transcript text: rows a soft wrap split join again (their
    /// hanging indent dropped), real line ends stay; no trailing blanks.
    fn picked_text(&self) -> Option<String> {
        let ((r0, c0), (r1, c1)) = self.picked_span()?;
        // (text, continues into the next row with this joint)
        let rows: Vec<(String, Option<&'static str>)> = (r0..=r1)
            .map(|index| {
                let row = self.content_row(index).unwrap_or_default();
                let from = if index == r0 { c0 } else { 0 };
                let to = if index == r1 { c1 } else { usize::MAX };
                let text: String = layout::slice(&row, from..to)
                    .iter()
                    .map(|run| run.text.as_str())
                    .collect();
                (text.trim_end().to_string(), layout::soft_break(&row))
            })
            .collect();
        // Drop the layout's left gutter (the answer marker and indent),
        // judged on rows that start a line (continuations hang deeper).
        let lead = |line: &str| line.chars().take_while(|c| *c == ' ' || *c == '●').count();
        let starts = |n: usize| n == 0 || rows[n - 1].1.is_none();
        let gutter = rows
            .iter()
            .enumerate()
            .filter(|(n, (line, _))| starts(*n) && !line.trim().is_empty())
            .map(|(_, (line, _))| lead(line))
            .min()
            .unwrap_or(0);
        let mut text = String::new();
        for (n, (line, joint)) in rows.iter().enumerate() {
            let line = if starts(n) {
                line.chars().skip(gutter).collect::<String>()
            } else {
                line.trim_start().to_string()
            };
            text.push_str(&line);
            if n + 1 < rows.len() {
                text.push_str(joint.unwrap_or("\n"));
            }
        }
        let text = text.trim_matches('\n').to_string();
        (!text.is_empty()).then_some(text)
    }

    /// Content row under a transcript screen row.
    fn content_at(&self, row: usize) -> usize {
        let (start, pad) = self.shown_from;
        start + row.saturating_sub(pad)
    }

    /// Cells of the word around `col` in a content row.
    fn word_at(&self, index: usize, col: usize) -> (usize, usize) {
        let row = self.content_row(index).unwrap_or_default();
        let mut cells: Vec<(usize, char)> = Vec::new();
        let mut at = 0;
        for c in row.iter().flat_map(|run| run.text.chars()) {
            cells.push((at, c));
            at += unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        }
        let word = |c: char| c.is_alphanumeric() || c == '_';
        let Some(here) = cells.iter().rposition(|(start, _)| *start <= col) else {
            return (col, col);
        };
        if !word(cells[here].1) {
            return (cells[here].0, cells[here].0 + 1);
        }
        let mut first = here;
        while first > 0 && word(cells[first - 1].1) {
            first -= 1;
        }
        let mut last = here;
        while last + 1 < cells.len() && word(cells[last + 1].1) {
            last += 1;
        }
        let end = cells.get(last + 1).map_or(at, |(start, _)| *start);
        (cells[first].0, end)
    }

    /// Positive = older content. Wheel and trackpad land here.
    pub fn scroll_by(&mut self, rows: isize) {
        self.scroll = self.scroll.saturating_add_signed(rows).min(self.max_scroll);
        // The rows under the pointer moved: nothing is hovered until it does.
        self.hovered = None;
        self.pointer = None;
    }

    /// The mouse wheel or touchpad, in rows (> 0 is up), exactly as the
    /// system reports it (a wheel notch is its scroll-lines setting, 3 by
    /// default). It scrolls what is under it, like any desktop app: an open
    /// list scrolls its view and leaves the selection alone; otherwise the
    /// transcript scrolls. Fractions add up, so slow touchpad strokes move.
    pub fn wheel(&mut self, rows: f32) {
        // Over the log dialog the wheel scrolls the log, not the transcript.
        if self.log.is_some() {
            self.scroll_log(rows as isize);
            return;
        }
        if self.wheel_mode != self.mode {
            self.wheel_mode = self.mode;
            self.wheel_rest = 0.0;
        }
        let rows = self.wheel_rest + rows;
        // A hair of slack: four quarter-rows make a row, not 0.9999.
        let whole = (rows + rows.signum() * 1e-3).trunc();
        self.wheel_rest = rows - whole;
        if whole == 0.0 {
            return;
        }
        match self.mode {
            Mode::Picker => {
                // A delete waiting for y belongs to the row it was asked on.
                self.confirm = None;
                self.picker.scroll_by(-(whole as isize), PICKER_ROWS);
            }
            Mode::Chat => self.scroll_by(whole as isize),
        }
    }

    /// Byte offset in the prompt under (row, col) of a visible prompt row.
    fn offset(&self, spot: usize, col: usize) -> usize {
        let spot = &self.input_map[spot];
        match col.checked_sub(2) {
            None => spot.start,
            Some(col) => spot.cols.get(col).copied().unwrap_or(spot.end),
        }
    }

    /// Press at a cell of the last frame. `count` = 1, 2, 3 for single,
    /// double, triple click.
    pub fn click(&mut self, row: usize, col: usize, count: usize, mods: Mods) -> Outcome {
        // Outside the centered column nothing is an element: the margin
        // is no row's (target_at), and a span hit ends at its text.
        let inside = col >= self.margin && col < self.margin + self.cols;
        let col = col.saturating_sub(self.margin);
        self.notice = None;
        let hit = self.hits.get(row).cloned().flatten().filter(|hit| {
            inside && (!span_hit(hit) || col < self.hit_widths.get(row).copied().unwrap_or(0))
        });
        // Status hints work in every mode: clicking one presses its key.
        if let Some(Hit::Zones(zones)) = &hit
            && let Some((_, key, mods)) = zones.iter().find(|(range, ..)| range.contains(&col))
        {
            return self.key(*key, *mods);
        }
        if self.mode == Mode::Picker {
            // Click outside the popup closes it, like Esc.
            self.mode = Mode::Chat;
            return Outcome::Redraw;
        }
        if self.dialog.is_some() {
            // A card over everything: a click anywhere closes it, like Esc.
            self.dialog = None;
            return Outcome::Redraw;
        }
        if self.log.is_some() {
            // A dialog over everything: a click anywhere closes it, like Esc.
            self.log = None;
            return Outcome::Redraw;
        }
        if self.on_scrollbar(row, col) {
            self.scrubbing = true;
            self.scrub(row);
            return Outcome::Redraw;
        }
        match hit {
            Some(Hit::Copy(copy)) => return self.copied(copy.code),
            Some(Hit::Open(path)) => return Outcome::Open(path),
            Some(Hit::Unqueue(text)) => {
                if let Some(inbox) = &self.steer
                    && let Ok(mut queue) = inbox.lock()
                    && let Some(at) = queue.iter().position(|queued| *queued == text)
                {
                    queue.remove(at);
                }
                self.notice("✓ dropped the queued message");
                return Outcome::Redraw;
            }
            Some(Hit::Job(id)) => {
                let doc = self.viewed_doc();
                let Some(jobs) = self.jobs(doc) else {
                    return Outcome::Redraw;
                };
                if self.cols > 0 && col + layout::CROSS >= self.cols {
                    // The × at the row's end stops it, TERM then KILL.
                    if jobs.stop(&id) {
                        self.notice(format!("✓ stopped {id}"));
                    }
                } else {
                    // Anywhere else on the row opens its log.
                    self.log = Some(JobLog {
                        jobs,
                        id,
                        scroll: 0,
                        term: Default::default(),
                    });
                }
                return Outcome::Redraw;
            }
            Some(Hit::Panel(name)) => {
                self.plugin_commands = self.client.commands();
                if let Some(index) = self.plugin_commands.iter().position(|c| c.name == name) {
                    self.run_plugin(index, "");
                }
                return Outcome::Redraw;
            }
            Some(Hit::Unfold(key)) => {
                let doc = self.client.app().selected().map_or(0, |doc| doc.id);
                // One click flips that step alone, whatever ctrl+o does.
                let open = !self.step_open(doc, key);
                self.fold_step(key, open, row);
                return Outcome::Redraw;
            }
            Some(Hit::Output(key)) => {
                self.toggle_output(key, row);
                return Outcome::Redraw;
            }
            None if self.mode == Mode::Chat && row < self.viewport => {
                let index = self.content_at(row);
                self.picked = Some(match count {
                    1 if mods.shift => match self.picked {
                        Some((anchor, _)) => (anchor, (index, col)),
                        None => ((index, col), (index, col)),
                    },
                    1 => ((index, col), (index, col)),
                    2 => {
                        let (a, b) = self.word_at(index, col);
                        ((index, a), (index, b))
                    }
                    // The wrapped line the row belongs to, all of its rows.
                    _ => {
                        let mut first = index;
                        while first > 0
                            && self
                                .content_row(first - 1)
                                .is_some_and(|row| layout::soft_break(&row).is_some())
                        {
                            first -= 1;
                        }
                        let mut last = index;
                        while self
                            .content_row(last)
                            .is_some_and(|row| layout::soft_break(&row).is_some())
                            && self.content_row(last + 1).is_some()
                        {
                            last += 1;
                        }
                        ((first, 0), (last, usize::MAX / 2))
                    }
                });
                self.picking = true;
                return Outcome::Redraw;
            }
            Some(Hit::Starter(index)) => self.use_starter(index),
            Some(Hit::Input(spot)) => {
                self.picked = None;
                let at = self.offset(spot, col);
                match count {
                    1 => self.editor.move_to(at, mods.shift),
                    2 => self.editor.select_word_at(at),
                    _ => self.editor.select_line_at(at),
                }
                self.dragging = true;
            }
            _ => {}
        }
        Outcome::Redraw
    }

    /// Last column of a transcript row, while the chat is scrollable.
    fn on_scrollbar(&self, row: usize, col: usize) -> bool {
        // The window draws it at its right edge, away from the text.
        if self.pixels {
            return self.max_scroll > 0
                && row < self.viewport
                && col + self.margin + 1 >= self.window_cols;
        }
        // The last cell of the column; with no margin, the window edge too.
        let edge = if self.margin == 0 {
            usize::MAX
        } else {
            self.cols
        };
        self.max_scroll > 0 && row < self.viewport && col + 1 >= self.cols && col <= edge
    }

    /// Scroll so the thumb sits under `row`.
    fn scrub(&mut self, row: usize) {
        let top = layout::scroll_top_at(self.total, self.viewport, row);
        self.scroll = self.max_scroll - top.min(self.max_scroll);
    }

    /// Mouse moved with the button held. True when the view changed.
    pub fn drag(&mut self, row: usize, col: usize) -> bool {
        let col = col.saturating_sub(self.margin);
        if self.scrubbing {
            let before = self.scroll;
            self.scrub(row.min(self.viewport.saturating_sub(1)));
            return before != self.scroll;
        }
        if self.picking {
            let row = row.min(self.viewport.saturating_sub(1));
            let head = (self.content_at(row), col);
            let before = self.picked;
            if let Some((anchor, _)) = self.picked {
                self.picked = Some((anchor, head));
            }
            return before != self.picked;
        }
        let (Some(first), Some(last)) = (self.input_map.first(), self.input_map.last()) else {
            return false;
        };
        if !self.dragging {
            return false;
        }
        // Above or below the box: select to the edge row.
        let spot = row.clamp(first.screen_row, last.screen_row) - first.screen_row;
        let at = self.offset(spot, col);
        let before = (self.editor.cursor(), self.editor.selection());
        self.editor.move_to(at, true);
        before != (self.editor.cursor(), self.editor.selection())
    }

    /// Button released. Returns the selection, for the primary clipboard.
    pub fn release(&mut self) -> Option<String> {
        self.scrubbing = false;
        if std::mem::take(&mut self.picking) {
            return self.picked_text();
        }
        std::mem::take(&mut self.dragging)
            .then(|| self.selected_text())
            .flatten()
    }

    /// Open the picker entry with this match index (from [`Popup::items`]).
    pub fn pick(&mut self, index: usize) -> Outcome {
        self.picker.select(index);
        self.open_selected()
    }

    /// Insert text: into the prompt (replacing a selection), or the picker
    /// filter (one line).
    pub fn paste(&mut self, text: &str) {
        self.notice = None;
        // A terminal or a clipboard brings the codes of whatever it came
        // through (colours, titles, bracketed-paste markers); the prompt
        // keeps only what was written.
        let text = crate::clean(text);
        // Pasting (or dropping, in terminals) image files attaches them.
        if self.mode == Mode::Chat {
            let paths = image_paths(&text);
            if !paths.is_empty() {
                for path in paths {
                    self.attach_file(path);
                }
                return;
            }
        }
        match self.mode {
            Mode::Picker => {
                // One line: the filter has no room for a newline.
                for character in text.chars().filter(|c| *c != '\n') {
                    self.picker.push(character);
                }
            }
            Mode::Chat => self.editor.insert(text.trim_end_matches('\n')),
        }
    }

    /// Drain agent output and catalog refreshes. True when the screen changed.
    pub fn poll(&mut self) -> bool {
        let mut changed = self.expire_notice(std::time::Instant::now());
        // What the other apps did to the sessions shared with them.
        changed |= self.mesh_poll();
        // A preview finished: lay the transcript out again with it.
        if crate::thumbs::take_ready() {
            self.invalidate_layout();
            changed = true;
        }
        while let Ok((number, prepared)) = self.preparing.try_recv() {
            changed = true;
            self.pending_images = self.pending_images.saturating_sub(1);
            self.prepared(number, prepared);
        }
        while let Ok(catalog) = self.catalogs.try_recv() {
            self.catalog = catalog;
            publish_available_models(&self.app, &self.catalog);
            if let Some(mesh) = self.mesh.as_ref() {
                mesh.link.publish_state("available_models");
            }
            changed = true;
        }
        if let Some(Ok(result)) = self.claude_done.as_ref().map(Receiver::try_recv) {
            self.claude_done = None;
            self.notice = Some(match result {
                Ok(()) => "✓ logged in to Claude · ctrl+l picks a Claude model".into(),
                Err(err) => format!("Claude login failed: {err}"),
            });
            changed = true;
        }
        // Asked for the model list while it was loading: here it is.
        if self.models_wanted && !self.catalog.entries().is_empty() {
            self.models_wanted = false;
            if self.mode == Mode::Chat {
                self.notice = None;
                self.open_models();
            }
        }
        // The card is on screen: keep it true, one ask per interval.
        if self.usage_due() {
            self.usage_fetch();
            changed = true;
        }
        while let Ok(mut msg) = self.worker.msgs.try_recv() {
            changed = true;
            // A run started before the session moved to another project still
            // names its old id: read it under the new one.
            match &mut msg {
                Msg::JobNote(doc) | Msg::Compacted { doc, .. } | Msg::Done { doc, .. } => {
                    *doc = self.renamed(*doc);
                }
                Msg::Agent(_) | Msg::Update(_) | Msg::Usage(_) => {}
            }
            match msg {
                Msg::Update(update) => self.apply(update),
                Msg::Agent(event) => self.agent_event(event),
                Msg::JobNote(doc) => self.job_note(doc),
                Msg::Usage(usage) => self.show_usage(usage),
                Msg::Compacted {
                    trigger,
                    doc,
                    hash,
                    messages,
                    before,
                    after,
                    by,
                } => self.compacted(trigger, doc, hash, messages, before, after, by),
                Msg::Done {
                    doc,
                    result,
                    messages,
                    changed,
                } => self.finish(doc, result, messages, changed),
            }
        }
        changed
    }

    fn apply(&mut self, update: AgentUpdate) {
        self.live_version = self.live_version.wrapping_add(1);
        match update {
            // A retried model call streams again from the start: drop what the
            // failed attempt showed since the last finished program.
            AgentUpdate::Attempt => {
                self.attempt_no += 1;
                self.last_data = std::time::Instant::now();
                self.retrying = None;
                while matches!(
                    self.live.last(),
                    Some(Segment::Thinking(_) | Segment::Text(_))
                ) || self.drafting()
                {
                    self.live.pop();
                }
            }
            AgentUpdate::Retry {
                attempt,
                max,
                secs,
                reason,
            } => {
                let at = std::time::Instant::now() + std::time::Duration::from_secs_f64(secs);
                self.last_data = std::time::Instant::now();
                self.retrying = Some((format!("{reason} · retry {attempt}/{max}"), at));
            }
            AgentUpdate::Thinking(delta) => {
                self.last_data = std::time::Instant::now();
                match self.live.last_mut() {
                    Some(Segment::Thinking(text)) => text.push_str(&delta),
                    _ => self.live.push(Segment::Thinking(delta)),
                }
            }
            AgentUpdate::Text(delta) => {
                self.last_data = std::time::Instant::now();
                match self.live.last_mut() {
                    Some(Segment::Text(text)) => text.push_str(&delta),
                    _ => self.live.push(Segment::Text(delta)),
                }
            }
            // The program as the model writes it: one row, updated per line.
            AgentUpdate::Drafting { title, lines } => {
                self.last_data = std::time::Instant::now();
                let row = Segment::Program {
                    title: title.unwrap_or_else(|| "writing a program".into()),
                    calls: Vec::new(),
                    summary: Some(format!(
                        "writing · {lines} line{}",
                        if lines == 1 { "" } else { "s" }
                    )),
                };
                if self.drafting() {
                    self.live.pop();
                }
                self.live.push(row);
            }
            AgentUpdate::Program { title } => {
                self.live_tail = None;
                if self.drafting() {
                    self.live.pop();
                }
                self.live.push(Segment::Program {
                    title,
                    calls: Vec::new(),
                    summary: None,
                });
            }
            // A call shows up when it starts and is updated in place when it ends,
            // so slow commands are visible while they run.
            AgentUpdate::Call(call) => {
                self.live_tail = None;
                if let Some(Segment::Program { calls, .. }) = self.program_mut() {
                    match calls.iter_mut().find(|(known, _)| known.id == call.id) {
                        Some((known, _)) => *known = call,
                        None => calls.push((call, std::time::Instant::now())),
                    }
                }
            }
            AgentUpdate::CallProgress(tail) => self.live_tail = Some(tail),
            AgentUpdate::ProgramDone {
                calls: count,
                secs,
                error,
            } => {
                self.live_tail = None;
                if let Some(Segment::Program { summary, calls, .. }) = self.program_mut() {
                    // A stopped program reports 0; the log knows what finished.
                    let count = count.max(calls.len());
                    let plural = if count == 1 { "" } else { "s" };
                    let mut text = format!("{count} call{plural} · {secs:.1}s");
                    if let Some(error) = error {
                        text.push_str(&format!(" · error: {error}"));
                    }
                    *summary = Some(text);
                }
            }
            AgentUpdate::Usage(usage) => {
                // The event carries the run's total so far; keep this call's
                // own share so the cache read updates with every model call
                // instead of averaging the whole run.
                self.call_usage = Usage {
                    input: usage.input.saturating_sub(self.usage.input),
                    output: usage.output.saturating_sub(self.usage.output),
                    cache_read: usage.cache_read.saturating_sub(self.usage.cache_read),
                    cache_write: usage.cache_write.saturating_sub(self.usage.cache_write),
                };
                self.usage = usage;
            }
            AgentUpdate::Checkpoint(messages) => self.checkpoint_run(messages),
            AgentUpdate::Steered(text) => self
                .live
                .push(Segment::User(text, std::time::SystemTime::now())),
            AgentUpdate::Job(text) => self.live.push(job_segment(&text)),
            AgentUpdate::Shown(images) => self.live.push(Segment::Images(images)),
            AgentUpdate::Compacting => self.live.push(Segment::Note {
                title: COMPACTING.into(),
                summary: "summarizing".into(),
            }),
            AgentUpdate::Nudge(programs) => self.live.push(Segment::Note {
                title: format!("{programs} programs without a change · reminded to write"),
                summary: "the model was told to write its plan down or start on the code".into(),
            }),
            AgentUpdate::Shed { calls, freed } => self.live.push(Segment::Note {
                title: format!(
                    "dropped {calls} old tool results · {} tokens freed",
                    tokens(freed)
                ),
                summary: "run them again if you need them".into(),
            }),
            // A program cd'd: the session moves to that directory.
            AgentUpdate::Cwd(cwd) => self.switch_project(&cwd),
            AgentUpdate::Compacted { before, after, by } => {
                let note = compaction_note(before, after, &by, "auto");
                match self
                    .live
                    .iter_mut()
                    .rev()
                    .find(|s| matches!(s, Segment::Note { title, .. } if title == COMPACTING))
                {
                    Some(segment) => *segment = note,
                    None => self.live.push(note),
                }
            }
        }
    }

    fn resolve_scope(&self, scope: &str) -> Option<DocId> {
        if let Some(&doc) = self.scope_docs.get(scope) {
            return Some(doc);
        }
        let rest = scope
            .strip_prefix(&self.project_tag())
            .and_then(|rest| rest.strip_prefix('#'))
            .unwrap_or(scope);
        rest.parse::<DocId>().ok().map(|doc| self.renamed(doc))
    }

    fn agent_event(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::Update { scope, id, update } => {
                let Some(doc) = self.resolve_scope(&scope) else {
                    return;
                };
                let live = self.agent_live.entry((doc, id)).or_default();
                match update {
                    AgentUpdate::Program { title } => {
                        live.program = title;
                        live.calls.clear();
                    }
                    AgentUpdate::Drafting { title, .. } => {
                        live.program = title.unwrap_or_else(|| "writing a program".into());
                        live.calls.clear();
                    }
                    AgentUpdate::Call(call) => {
                        match live.calls.iter_mut().find(|(known, _)| known.id == call.id) {
                            Some((known, _)) => *known = call,
                            None => live.calls.push((call, std::time::Instant::now())),
                        }
                    }
                    AgentUpdate::Thinking(_) => live.program = "thinking".into(),
                    AgentUpdate::Compacting => live.program = COMPACTING.into(),
                    _ => {}
                }
            }
            AgentEvent::Changed { scope, info, cost } => {
                let Some(doc) = self.resolve_scope(&scope) else {
                    return;
                };
                self.cost += cost;
                let list = self.agents.entry(doc).or_default();
                match list.iter_mut().find(|known| known.id == info.id) {
                    Some(known) => *known = info.clone(),
                    None => list.push(info.clone()),
                }
                let key = (doc, info.id.clone());
                if info.status == Status::Running {
                    let live = self.agent_live.entry(key).or_default();
                    live.started = Some(std::time::Instant::now());
                    return;
                }
                self.agent_live.remove(&key);
                // Its outcome stays in that session's transcript: inside the
                // live answer when that is the one in flight, so order is true.
                let price = if info.cost > 0.0 {
                    format!(" · ${:.4}", info.cost)
                } else {
                    String::new()
                };
                let turns = if info.turns == 1 { "turn" } else { "turns" };
                // Work left in its own worktree: the branch to merge.
                let branch = info
                    .worktree
                    .as_ref()
                    .map_or_else(String::new, |tree| format!(" · ⎇ {}", tree.branch));
                let row = Segment::Agent {
                    id: info.id.clone(),
                    title: agent_title(&info),
                    status: format!(
                        "{} · {} {turns}{price}{branch}",
                        info.status.label(),
                        info.turns
                    ),
                    activity: String::new(),
                    calls: Vec::new(),
                };
                if self.live_doc == Some(doc) {
                    self.live.push(row);
                } else {
                    self.append_to(doc, &serialize(&[row]));
                }
            }
        }
    }

    /// The program row calls belong to: the newest one, skipping notes.
    fn program_mut(&mut self) -> Option<&mut Segment> {
        self.live
            .iter_mut()
            .rev()
            .find(|segment| matches!(segment, Segment::Program { .. }))
    }

    /// The last live row is a program still being written.
    fn drafting(&self) -> bool {
        matches!(
            self.live.last(),
            Some(Segment::Program { summary: Some(summary), calls, .. })
                if calls.is_empty() && summary.starts_with("writing")
        )
    }

    /// The dock: exactly DOCK_ROWS rows per running subagent of `doc`.
    /// One queued steering message: its text dim and one row high, with the
    /// × that drops it flush right while the pointer is on the row.
    fn queued_row(&self, text: &str, cols: usize, hovered: bool, crossed: bool) -> Row {
        let text = text.replace('\n', " ");
        let room = cols.saturating_sub(4 + 3);
        let body = if text.width() > room {
            format!("{}…", layout::clip(&text, room.saturating_sub(1)))
        } else {
            text
        };
        let fill = cols.saturating_sub(4 + body.width() + 3);
        let (mark, paint) = match (hovered, crossed) {
            // Red on the × itself: a click there drops the message.
            (true, true) => ("×", Paint::fg(NIGHT.error)),
            (true, false) => ("×", Paint::fg(NIGHT.muted)),
            (false, _) => (" ", DIM),
        };
        layout::slice(
            &[
                run("  ❯ ", DIM),
                run(body, DIM),
                run(" ".repeat(fill), DIM),
                run(format!(" {mark} "), paint),
            ],
            0..cols,
        )
    }

    /// Steering messages the agent has not read yet, oldest first.
    fn queued(&self) -> Vec<String> {
        self.steer
            .as_ref()
            .and_then(|inbox| inbox.lock().ok().map(|queue| queue.clone()))
            .unwrap_or_default()
    }

    /// The running call's output tail: its last lines, pinned above the
    /// dock while the call runs so a long command shows its progress.
    fn progress_rows(&self, width: usize) -> Vec<Row> {
        let Some(tail) = &self.live_tail else {
            return Vec::new();
        };
        let lines: Vec<&str> = tail.lines().collect();
        lines
            .iter()
            .rev()
            .take(4)
            .rev()
            .map(|line| {
                let line = line.rsplit('\r').next().unwrap_or_default();
                if width <= 2 {
                    Row::new()
                } else {
                    let clipped = clip_text(line, width - 2);
                    vec![run(format!("  {clipped}"), Paint::fg(NIGHT.muted))]
                }
            })
            .collect()
    }

    fn dock(&self, doc: DocId, width: usize) -> Vec<(Row, DockLink)> {
        // The plugins' panel, then background jobs (what the session is
        // running), then the agents.
        let mut rows: Vec<(Row, DockLink)> = self
            .panel_rows(doc, width)
            .into_iter()
            .map(|(row, opens)| (row, opens.map_or(DockLink::None, DockLink::Panel)))
            .collect();
        rows.extend(self.job_rows(doc, width));
        let mut agents = Vec::new();
        for segment in self.agent_rows(doc) {
            let Segment::Agent {
                id,
                title,
                status,
                activity,
                mut calls,
            } = segment
            else {
                continue;
            };
            // Only the newest call (else what it is doing): exactly
            // DOCK_ROWS rows per agent, so the dock never changes height
            // while agents work.
            let skip = calls.len().saturating_sub(1);
            calls.drain(..skip);
            let lines = crate::answer_lines(&serialize(&[Segment::Agent {
                id,
                title,
                status,
                activity,
                calls,
            }]));
            let mut laid = layout::turn_rows(&lines, width, None, layout::Fold::all(), true).rows;
            laid.resize(DOCK_ROWS, Row::new());
            agents.extend(laid);
        }
        if !rows.is_empty() && !agents.is_empty() {
            agents.insert(0, Row::new());
        }
        rows.extend(agents.into_iter().map(|row| (row, DockLink::None)));
        // Air between the transcript and the dock.
        if !rows.is_empty() {
            rows.insert(0, (Row::new(), DockLink::None));
        }
        rows
    }

    /// The session's running background jobs, as dock rows, each with the id
    /// of the job it stands for (so a click can act on it).
    fn job_rows(&self, doc: DocId, width: usize) -> Vec<(Row, DockLink)> {
        let Some(jobs) = self.jobs(doc) else {
            return Vec::new();
        };
        layout::job_rows(&jobs.running(), width)
            .into_iter()
            .map(|(row, id)| (row, id.map_or(DockLink::None, DockLink::Job)))
            .collect()
    }

    /// Running subagents of `doc` as live rows: each with its current
    /// program and its last few calls, updated as they run.
    fn agent_rows(&self, doc: DocId) -> Vec<Segment> {
        let Some(list) = self.agents.get(&doc) else {
            return Vec::new();
        };
        list.iter()
            .filter(|info| info.status == Status::Running)
            .map(|info| {
                let live = self.agent_live.get(&(doc, info.id.clone()));
                let secs = live
                    .and_then(|live| live.started)
                    .map_or(0.0, |started| started.elapsed().as_secs_f64());
                let doing = live
                    .map(|live| live.program.as_str())
                    .filter(|program| !program.is_empty())
                    .unwrap_or("starting…");
                let calls = live
                    .map(|live| {
                        let skip = live.calls.len().saturating_sub(AGENT_CALLS);
                        live.calls[skip..].to_vec()
                    })
                    .unwrap_or_default();
                Segment::Agent {
                    id: info.id.clone(),
                    title: agent_title(info),
                    status: format!("{secs:.0}s"),
                    activity: one_line(doing),
                    calls,
                }
            })
            .collect()
    }

    /// Store the finished answer in the session it was asked in, even if the
    /// user switched sessions meanwhile.
    fn finish(
        &mut self,
        doc: DocId,
        result: Result<Run, AiError>,
        messages: Vec<Message>,
        changed: Vec<String>,
    ) {
        let mut segments = std::mem::take(&mut self.live);
        // Calls still running when the run ended were killed with it.
        for segment in &mut segments {
            if let Segment::Program { calls, .. } = segment {
                for (call, _) in calls.iter_mut().filter(|(call, _)| call.running) {
                    call.running = false;
                    call.ok = false;
                    call.info = "stopped".into();
                }
            }
        }
        self.live_doc = None;
        self.cancel = None;
        // Typed after the run's last turn: it never reached the model.
        let late = self
            .steer
            .take()
            .map(|inbox| shroom_harness::engine::drain(&inbox))
            .unwrap_or_default();
        self.retrying = None;
        self.attempt_no = 0;
        self.clock.finish();
        let cancelled = matches!(&result, Err(err) if err.kind == Kind::Cancelled);
        let mut body = serialize(&segments);
        // Out of allowance: find out when it resets, instead of a bare 429.
        let mut rate_limited = false;
        match &result {
            Ok(run) => {
                self.cost += run.cost.total;
                self.failed = None;
            }
            Err(_) if cancelled => {
                self.notice = Some("stopped · enter on an empty box continues".into());
                body.push_str("*(stopped)*\n");
                self.failed = Some(doc);
            }
            Err(err) => {
                let key = self
                    .entry()
                    .and_then(|entry| entry.key_env().map(String::from));
                rate_limited = err.kind == Kind::RateLimit;
                let line = friendly_error(err, &self.settings.model, key.as_deref());
                // In the chat, where it stays; the status line keeps its
                // hints (enter continues) instead of repeating it.
                body.push_str(&format!("{}{line}\n", crate::FAIL));
                self.failed = Some(doc);
                if err.kind == Kind::Auth {
                    self.key_wanted = true;
                }
            }
        }
        if rate_limited && shroom_harness::ai::claude::active() {
            self.usage_now();
        }
        if !changed.is_empty() {
            body.push_str(&changes_line(&changed));
        }
        if !body.trim().is_empty() {
            // Its message's clock: when the answer was written down.
            let clock = if body.trim().is_empty() {
                String::new()
            } else {
                crate::clock_line(std::time::SystemTime::now())
            };
            self.append_to(doc, &format!("{clock}{body}\n"));
        }
        // The answer is in the session now: nothing left to recover.
        self.queue(Save::Remove(doc, Slot::Live));
        self.show_context(doc, &messages);
        // The agent leaves `messages` valid even after an error (every tool
        // call answered), so a continue picks up with full tool context.
        self.save_conversation(doc, &messages);
        self.conversations.insert(doc, messages);
        self.mesh_meta(doc);
        if !late.is_empty() && !cancelled && self.client.app().selected().map(|d| d.id) == Some(doc)
        {
            // Whatever the user is typing now waits behind it.
            let draft = self.editor.text().to_string();
            self.editor = Editor::default();
            self.editor.insert(&late.join("\n\n"));
            self.send();
            self.editor.insert(&draft);
        }
        self.tell_plugins(doc, &result, cancelled);
        // A stop leaves the notes for the next run, which reads them first.
        if !cancelled {
            self.wake_jobs();
            // Heavy and now quiet: write the next compaction ahead of time.
            self.precompute_idle(doc);
        }
    }

    /// Tell the plugins how a run of `doc` ended; one may start the next.
    /// Only a run that finished well, with nothing else waiting, continues.
    fn tell_plugins(&mut self, doc: DocId, result: &Result<Run, AiError>, cancelled: bool) {
        let auto = std::mem::take(&mut self.auto_run);
        let count = self.auto_runs.entry(doc).or_default();
        *count = if auto { *count + 1 } else { 0 };
        let count = *count;
        let outcome = match result {
            Ok(_) => "done",
            Err(_) if cancelled => "stopped",
            Err(_) => "error",
        };
        let (turns, tokens) = match result {
            Ok(run) => (run.turns, run.usage.input + run.usage.output),
            Err(_) => (0, 0),
        };
        let can = outcome == "done" && !self.clock.generating() && count < MAX_AUTO_RUNS;
        let mut extra = serde_json::Map::new();
        extra.insert("outcome".into(), outcome.into());
        extra.insert("turns".into(), turns.into());
        extra.insert("tokens".into(), tokens.into());
        extra.insert("auto".into(), auto.into());
        extra.insert("can_continue".into(), can.into());
        let ctx = plugin_ctx(&self.session_key(doc), extra);
        // Never wait on the plugins from a frame: if they are busy (a state
        // save, an agent's call), the run simply settles without a follow-up.
        let next = self.ext.try_lock().and_then(|mut ext| ext.settled(&ctx));
        self.stale_panel();
        if let Some(next) = next.filter(|_| can) {
            self.plugin_run(doc, next, true);
        } else if count >= MAX_AUTO_RUNS {
            self.notice = Some(format!(
                "plugins ran {MAX_AUTO_RUNS} times in a row · stopped"
            ));
        }
    }

    /// Start syncing with the mesh if this data directory asks for it. Never
    /// blocks: the node, or the connection, is made on the sync thread, and
    /// what is published before it is up waits there.
    fn mesh_open(&mut self) {
        if self.mesh.is_some() || self.mesh_tried {
            return;
        }
        self.mesh_tried = true;
        #[cfg(test)]
        let test = self.test_mesh.take();
        #[cfg(not(test))]
        let test: Option<shroom_mesh::Where> = None;
        let at = match test {
            Some(at) => Some(at),
            None if self.auto_mesh => Some(shroom_mesh::Where::Tailnet(
                self.data_dir.join("mycelium").join("mesh"),
            )),
            None => None,
        };
        let Some(at) = at else {
            return;
        };
        let device = self.local.device();
        let project = self
            .project
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("project")
            .to_string();
        // Sessions still waiting on the writer thread are not in the store
        // yet, so include what the client has in memory as well.
        let mut all_docs: std::collections::BTreeSet<DocId> =
            self.client.app().docs().iter().map(|doc| doc.id).collect();
        for slot in [
            Slot::Document,
            Slot::Live,
            Slot::Log,
            Slot::Model,
            Slot::Shared,
        ] {
            all_docs.extend(self.store.docs(slot));
        }
        let mut keys = HashMap::new();
        let mut docs = HashMap::new();
        let mut initial = Vec::new();
        for doc in all_docs {
            let key = self
                .store
                .read(doc, Slot::Shared)
                .map(|key| key.trim().to_string())
                .filter(|key| !key.is_empty())
                .unwrap_or_else(|| shroom_mesh::key_in(&device, &project, doc));
            if self.store.read(doc, Slot::Shared).as_deref() != Some(key.as_str()) {
                self.store.write(doc, Slot::Shared, &key);
            }
            keys.insert(doc, key.clone());
            docs.insert(key.clone(), doc);
            // Model pick: local wins; otherwise take the network's.
            let model_key = format!("model:{key}");
            if let Some(pick) = self.store.read(doc, Slot::Model) {
                if self.app.get(&model_key).as_deref() != Some(pick.as_str()) {
                    self.app.set(&model_key, &pick);
                }
            } else if let Some(pick) = self.app.get(&model_key) {
                self.store.write(doc, Slot::Model, &pick);
            }
            let title = self
                .document(doc)
                .map(|document| document.title.clone())
                .unwrap_or_default();
            let body = self
                .document(doc)
                .map(|document| document.body.clone())
                .filter(|body| !body.is_empty());
            let records = self
                .load_conversation(doc)
                .map(|messages| transcript::records(&messages))
                .filter(|records| !records.is_empty());
            let meta = self.session_meta(doc, &title);
            initial.push((key, title, body, records, meta));
        }
        let link =
            shroom_mesh::Link::open_shared(at, docs.keys().cloned().collect(), self.app.clone());
        self.mesh = Some(Sharing {
            link,
            device,
            keys,
            docs,
        });
        let project = self.project.display().to_string();
        for (key, title, body, records, meta) in initial {
            let Some(mesh) = self.mesh.as_ref() else {
                break;
            };
            mesh.link.share(&key, &title, &project);
            mesh.link.meta(&key, meta);
            // Startup copies seed an empty stream, but never roll back one
            // another app has already moved on.
            if let Some(body) = body {
                mesh.link.seed_body(&key, &body);
            }
            if let Some(records) = records {
                mesh.link.seed_log(&key, &records);
            }
        }
    }

    /// Everything the mesh heard since the last frame, applied without
    /// waiting. True when a session changed and the frame must be drawn
    /// again.
    fn mesh_poll(&mut self) -> bool {
        self.mesh_open();
        let mut changed = false;
        let now = std::time::Instant::now();
        let before = self.remote_live.len();
        self.remote_live
            .retain(|_, (_, at)| now.saturating_duration_since(*at) < REMOTE_LIVE_TIMEOUT);
        if self.remote_live.len() != before {
            self.remote_live_version = self.remote_live_version.wrapping_add(1);
            changed = true;
        }
        let dirty = self.app.take_dirty();
        if let Some(mesh) = self.mesh.as_ref() {
            for key in dirty {
                mesh.link.publish_state(&key);
            }
        }
        while let Some(heard) = self.mesh.as_ref().and_then(|mesh| mesh.link.poll()) {
            changed |= self.heard(heard);
        }
        self.mesh_live();
        changed
    }

    /// One thing another app did to a shared session, in the terms this app
    /// thinks in: a session, its transcript, its conversation.
    fn heard(&mut self, heard: shroom_mesh::Heard) -> bool {
        use shroom_mesh::Heard;
        match heard {
            Heard::Session { key, title, .. } => {
                if let Some(doc) = self
                    .mesh
                    .as_ref()
                    .and_then(|mesh| mesh.docs.get(&key).copied())
                {
                    // Renamed over there: take the name, without saying it
                    // back (a rename is not published by the app).
                    let renamed = self
                        .document(doc)
                        .is_some_and(|document| document.title != title && !title.is_empty());
                    if renamed {
                        self.dispatch(Action::RenameTo(doc, title));
                    }
                    return renamed;
                }
                // This device's own, deleted here since: not to come back.
                let mine = self
                    .mesh
                    .as_ref()
                    .is_some_and(|mesh| key.starts_with(&format!("{}.", mesh.device)));
                if mine {
                    return false;
                }
                // A session another device started: a document here too, so
                // it reads, continues and can be answered in this app.
                let before = self.client.app().selected().map(|document| document.id);
                self.hearing_new = true;
                self.dispatch(Action::New);
                self.hearing_new = false;
                let Some(doc) = self.client.app().selected().map(|document| document.id) else {
                    return false;
                };
                self.dispatch(Action::Rename(title));
                if let Some(before) = before {
                    self.dispatch(Action::Select(before));
                }
                self.store.write(doc, Slot::Shared, &key);
                if let Some(mesh) = self.mesh.as_mut() {
                    mesh.keys.insert(doc, key.clone());
                    mesh.docs.insert(key.clone(), doc);
                }
                if let Some(pick) = self.pending_models.remove(&key) {
                    self.store.write(doc, Slot::Model, &pick);
                    if self.client.app().selected().map(|d| d.id) == Some(doc) {
                        self.restore_model(doc);
                    }
                }
                true
            }
            Heard::Body { key, text } => {
                let Some(doc) = self
                    .mesh
                    .as_ref()
                    .and_then(|mesh| mesh.docs.get(&key).copied())
                else {
                    return false;
                };
                let Some(body) = self.document(doc).map(|document| document.body.clone()) else {
                    return false;
                };
                if body == text {
                    return false;
                }
                // What grew, appended; anything else is a rewind or a
                // rewrite, and the whole transcript replaces this one.
                match text.strip_prefix(&body) {
                    Some(more) if !more.is_empty() => {
                        self.dispatch(Action::AppendTo(doc, more.to_string()));
                    }
                    _ => {
                        if !body.is_empty() {
                            self.dispatch(Action::TruncateTo(doc, 0));
                        }
                        if !text.is_empty() {
                            self.dispatch(Action::AppendTo(doc, text));
                        }
                    }
                }
                true
            }
            Heard::Log { key, records } => {
                let Some(doc) = self
                    .mesh
                    .as_ref()
                    .and_then(|mesh| mesh.docs.get(&key).copied())
                else {
                    return false;
                };
                // A turn running here owns the conversation until it saves
                // it: the next change carries this one anyway.
                if self.live_doc == Some(doc) {
                    return false;
                }
                let messages = transcript::messages(&records);
                let known = self
                    .conversations
                    .get(&doc)
                    .cloned()
                    .or_else(|| self.load_conversation(doc));
                if known.as_ref() == Some(&messages) {
                    return false;
                }
                self.queue(Save::Put(doc, Slot::Log, transcript::write(&messages)));
                self.conversations.insert(doc, messages);
                true
            }
            Heard::Live { key, text } => {
                let Some(doc) = self
                    .mesh
                    .as_ref()
                    .and_then(|mesh| mesh.docs.get(&key).copied())
                else {
                    return false;
                };
                // A run here owns the screen until it finishes; the other
                // app's tail would be drawn under ours.
                if self.live_doc == Some(doc) {
                    return false;
                }
                if text.is_empty() {
                    let had = self.remote_live.remove(&doc).is_some();
                    if had {
                        self.remote_live_version = self.remote_live_version.wrapping_add(1);
                    }
                    return had;
                }
                let changed = self
                    .remote_live
                    .get(&doc)
                    .is_none_or(|(old, _)| old != &text);
                if changed {
                    self.remote_live_version = self.remote_live_version.wrapping_add(1);
                }
                self.remote_live
                    .insert(doc, (text, std::time::Instant::now()));
                changed
            }
            Heard::State { key, value } => self.heard_state(&key, value),
            Heard::Prompt {
                key,
                id,
                text,
                model,
                effort,
            } => self.heard_remote_prompt(&key, id, text, model, effort),
            Heard::Abort { key } => self.heard_remote_abort(&key),
            Heard::Meta { .. } | Heard::Status { .. } => false,
        }
    }

    /// Execute a prompt sent by another device (e.g. Vibro on a phone) for a
    /// session owned by this PC, keeping tool execution and files local here.
    fn heard_remote_prompt(
        &mut self,
        key: &str,
        id: String,
        text: String,
        model: Option<String>,
        effort: Option<String>,
    ) -> bool {
        let Some((doc, owner)) = self.mesh.as_ref().and_then(|mesh| {
            mesh.docs
                .get(key)
                .copied()
                .map(|d| (d, mesh.device.clone()))
        }) else {
            return false;
        };
        if shroom_mesh::session_owner(key) != Some(owner.as_str()) {
            return false;
        }
        if !id.is_empty() && !self.handled_remote_prompts.insert(id) {
            return false;
        }
        let text = text.trim().to_string();
        if text.is_empty() {
            return false;
        }
        if self.clock.generating() {
            if self.live_doc == Some(doc)
                && let Some(inbox) = &self.steer
            {
                if let Ok(mut queue) = inbox.lock() {
                    queue.push(text);
                }
                return true;
            }
            self.pending_remote_prompts
                .push_back((doc, text, model, effort));
            return true;
        }
        self.run_remote_prompt(doc, text, model, effort)
    }

    fn run_remote_prompt(
        &mut self,
        doc: DocId,
        prompt: String,
        model: Option<String>,
        effort: Option<String>,
    ) -> bool {
        let mut messages = match self.conversations.get(&doc) {
            Some(messages) => messages.clone(),
            None => self.load_conversation(doc).unwrap_or_else(|| {
                let lines: Vec<String> = self
                    .document(doc)
                    .map(|d| d.body.lines().map(str::to_string).collect())
                    .unwrap_or_default();
                history(&lines)
            }),
        };
        self.take_precompacted(doc, &mut messages);
        let turn = format!(
            "{}{}",
            crate::clock_line(std::time::SystemTime::now()),
            crate::user_turn(&prompt)
        );
        let body_len = self.body_len(doc);
        let mark = git::Mark::new(&prompt, body_len, messages.len());
        messages.push(Message::user(prompt));
        self.append_to(doc, &turn);
        if let Some(document) = self.document(doc)
            && is_default_title(&document.title)
            && let Some(name) = first_prompt(&document.body)
        {
            self.dispatch(Action::RenameTo(doc, name));
        }
        let prev_model = self.settings.model.clone();
        let prev_effort = self.settings.effort;
        let selected_same = self.client.app().selected().map(|d| d.id) == Some(doc);
        if let Some(m) = model.filter(|m| !m.is_empty() && self.catalog.find(m).is_some()) {
            self.settings.model = m;
        } else if !selected_same
            && let Some(saved) = self.store.read(doc, Slot::Model)
            && let Ok(pick) = serde_json::from_str::<serde_json::Value>(&saved)
            && let Some(m) = pick.get("model").and_then(|v| v.as_str())
        {
            self.settings.model = m.to_string();
        }
        if let Some(eff) = effort.as_deref().and_then(Effort::parse) {
            self.settings.effort = Some(eff);
        }
        self.failed = None;
        let launched = self.launch(doc, messages, mark);
        if !selected_same {
            self.settings.model = prev_model;
            self.settings.effort = prev_effort;
        }
        launched
    }

    fn heard_remote_abort(&mut self, key: &str) -> bool {
        let Some((doc, owner)) = self.mesh.as_ref().and_then(|mesh| {
            mesh.docs
                .get(key)
                .copied()
                .map(|d| (d, mesh.device.clone()))
        }) else {
            return false;
        };
        if shroom_mesh::session_owner(key) != Some(owner.as_str()) {
            return false;
        }
        if self.live_doc == Some(doc)
            && let Some(cancel) = &self.cancel
        {
            cancel.cancel();
            return true;
        }
        false
    }

    /// Another device changed app-wide state: apply it to the running app.
    fn heard_state(&mut self, key: &str, value: Option<String>) -> bool {
        if key == "settings" {
            if let Some(text) = value
                && let Ok(saved) = serde_json::from_str::<Settings>(&text)
            {
                self.settings = saved;
                self.invalidate_layout();
                return true;
            }
            return false;
        }
        if key == "keys" {
            load_keys(&self.app);
            return false;
        }
        if key == "limits" {
            if let Some(text) = value
                && let Ok(limits) = serde_json::from_str::<HashMap<String, u64>>(&text)
            {
                self.compactor.replace_limits(limits);
            }
            return false;
        }
        if let Some(name) = key.strip_prefix("image/") {
            if let Some(bytes) = self.app.get_bytes(key) {
                shroom_harness::ai::image::remember(name, &bytes);
            }
            self.invalidate_layout();
            return true;
        }
        if key.starts_with("ext/") || key.starts_with("ext-state/") {
            self.ext.replace(ext_from_app(&self.app));
            return true;
        }
        if let Some(mesh_key) = key.strip_prefix("model:") {
            let known = self
                .mesh
                .as_ref()
                .and_then(|mesh| mesh.docs.get(mesh_key).copied());
            let Some(doc) = known else {
                match value {
                    Some(text) => {
                        self.pending_models.insert(mesh_key.to_string(), text);
                    }
                    None => {
                        self.pending_models.remove(mesh_key);
                    }
                }
                return false;
            };
            match value {
                Some(text) => {
                    self.store.write(doc, Slot::Model, &text);
                    if self.client.app().selected().map(|d| d.id) == Some(doc) {
                        self.restore_model(doc);
                    }
                    true
                }
                None => {
                    self.store.remove(doc, Slot::Model);
                    true
                }
            }
        } else {
            false
        }
    }

    /// This session's document, if it is in the list.
    fn document(&self, id: DocId) -> Option<&shroom_core::Doc> {
        self.client.app().docs().iter().find(|doc| doc.id == id)
    }

    /// The key this session has on the mesh, sharing it now if it is new.
    fn mesh_key(&mut self, doc: DocId) -> Option<String> {
        if let Some(key) = self.mesh.as_ref()?.keys.get(&doc) {
            return Some(key.clone());
        }
        let device = self.mesh.as_ref()?.device.clone();
        let project = self
            .project
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("project")
            .to_string();
        let key = shroom_mesh::key_in(&device, &project, doc);
        let title = self
            .document(doc)
            .map(|document| document.title.clone())
            .unwrap_or_default();
        let project = self.project.display().to_string();
        let body = self
            .document(doc)
            .map(|document| document.body.clone())
            .filter(|body| !body.is_empty());
        let records = self
            .load_conversation(doc)
            .map(|messages| transcript::records(&messages))
            .filter(|records| !records.is_empty());
        self.store.write(doc, Slot::Shared, &key);
        let model_key = format!("model:{key}");
        if let Some(pick) = self.store.read(doc, Slot::Model) {
            if self.app.get(&model_key).as_deref() != Some(pick.as_str()) {
                self.app.set(&model_key, &pick);
            }
        } else if let Some(pick) = self.app.get(&model_key) {
            self.store.write(doc, Slot::Model, &pick);
        }
        let mesh = self.mesh.as_mut()?;
        mesh.keys.insert(doc, key.clone());
        mesh.docs.insert(key.clone(), doc);
        mesh.link.share(&key, &title, &project);
        // A session shared after it already has text gets that text now,
        // unless the shared stream already moved past this startup copy.
        if let Some(body) = body {
            mesh.link.seed_body(&key, &body);
        }
        if let Some(records) = records {
            mesh.link.seed_log(&key, &records);
        }
        Some(key)
    }

    /// Stream this app's live run to the other windows, coalesced while it
    /// changes and heartbeated while it waits; clear it when the run ends.
    fn mesh_live(&mut self) {
        let now = std::time::Instant::now();
        match self.live_doc {
            Some(doc) => {
                if let Some((old, _, _)) = self.live_sent
                    && old != doc
                {
                    self.publish_live(old, "");
                    self.live_sent = None;
                }
                let due = match &self.live_sent {
                    Some((sent, version, at)) => {
                        *sent == doc
                            && ((*version != self.live_version && at.elapsed() >= LIVE_SEND_EVERY)
                                || at.elapsed() >= LIVE_HEARTBEAT)
                    }
                    None => true,
                };
                if !due {
                    return;
                }
                let text = serialize(&self.live);
                if text.is_empty() && self.live_sent.is_none() {
                    return;
                }
                if self.publish_live(doc, &text) {
                    self.live_sent = Some((doc, self.live_version, now));
                }
            }
            None => {
                if let Some((doc, _, _)) = self.live_sent.take() {
                    self.publish_live(doc, "");
                }
            }
        }
    }

    fn publish_live(&mut self, doc: DocId, text: &str) -> bool {
        let Some(key) = self.mesh_key(doc) else {
            return false;
        };
        let Some(mesh) = self.mesh.as_ref() else {
            return false;
        };
        mesh.link.live(&key, text);
        true
    }

    /// Publish a session's transcript as it now reads. Called after every
    /// local change; the sync thread appends only what the stream lacks.
    fn mesh_body(&mut self, doc: DocId) {
        if self.mesh.is_none() {
            return;
        }
        let Some(key) = self.mesh_key(doc) else {
            return;
        };
        let Some(body) = self.document(doc).map(|document| document.body.clone()) else {
            return;
        };
        if let Some(mesh) = self.mesh.as_ref() {
            mesh.link.body(&key, &body);
        }
    }

    fn session_meta(&self, doc: DocId, title: &str) -> shroom_mesh::SessionMeta {
        let updated_ms = self
            .used_at
            .get(&doc)
            .copied()
            .or_else(|| self.store.used(doc))
            .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_millis() as u64);
        let model = self
            .store
            .read(doc, Slot::Model)
            .and_then(|text| serde_json::from_str::<SessionModel>(&text).ok())
            .map(|pick| pick.model);
        shroom_mesh::SessionMeta {
            title: title.to_string(),
            project: self.project.display().to_string(),
            updated_ms,
            running: self.live_doc == Some(doc),
            model,
        }
    }

    fn mesh_meta(&self, doc: DocId) {
        let Some(mesh) = self.mesh.as_ref() else {
            return;
        };
        let Some(key) = mesh.keys.get(&doc) else {
            return;
        };
        let title = self
            .document(doc)
            .map(|document| document.title.clone())
            .unwrap_or_default();
        mesh.link.meta(key, self.session_meta(doc, &title));
    }

    /// Say which session this is again: its title, and its project.
    fn mesh_announce(&mut self, doc: DocId) {
        let Some(key) = self
            .mesh
            .as_ref()
            .and_then(|mesh| mesh.keys.get(&doc).cloned())
        else {
            return;
        };
        let title = self
            .document(doc)
            .map(|document| document.title.clone())
            .unwrap_or_default();
        let project = self.project.display().to_string();
        if let Some(mesh) = self.mesh.as_ref() {
            mesh.link.share(&key, &title, &project);
        }
    }

    /// Save `doc`'s exact conversation, as the records `mycelium-agents`
    /// writes too: one line per prompt, answer or tool result.
    /// The store's writer thread, started on the first write. Every store
    /// write is a `write_durably` (fsync, rename, directory fsync), and on
    /// the event loop those froze the window for as long as the disk took:
    /// minutes, with a nix build filling the write queue.
    fn writes(&self) -> &Sender<Save> {
        self.writes
            .get_or_init(|| spawn_writer(self.store.clone(), self.pending_writes.clone()))
    }

    /// Queues a store write, counting it against its session until the
    /// writer has landed it (see `flush_writes_for`).
    fn queue(&self, save: Save) {
        let doc = match &save {
            Save::Put(doc, ..) | Save::Remove(doc, _) => Some(*doc),
            Save::Flush(_) => None,
        };
        if let Some(doc) = doc {
            let mut pending = self
                .pending_writes
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *pending.entry(doc).or_insert(0) += 1;
        }
        if self.writes().send(save).is_err()
            && let Some(doc) = doc
        {
            let mut pending = self
                .pending_writes
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(left) = pending.get_mut(&doc) {
                *left = left.saturating_sub(1);
                if *left == 0 {
                    pending.remove(&doc);
                }
            }
        }
    }

    /// Waits for everything queued to land: quitting, or restarting into a
    /// new binary, must not lose the last checkpoint.
    fn flush_writes(&self) {
        let Some(writer) = self.writes.get() else {
            return;
        };
        let (ack, done) = mpsc::channel();
        if writer.send(Save::Flush(ack)).is_ok() {
            let _ = done.recv();
        }
    }

    /// Waits for this session's queued writes to land, and no other's:
    /// reading its last checkpoint must see it, without waiting behind
    /// another session's fsync on a busy disk.
    fn flush_writes_for(&self, doc: DocId) {
        {
            let pending = self
                .pending_writes
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if pending.get(&doc).is_none_or(|left| *left == 0) {
                return;
            }
        }
        let Some(writer) = self.writes.get() else {
            return;
        };
        let (ack, done) = mpsc::channel();
        if writer.send(Save::Flush(ack)).is_ok() {
            let _ = done.recv();
        }
    }

    fn save_conversation(&self, doc: DocId, messages: &[Message]) {
        self.queue(Save::Put(doc, Slot::Log, transcript::write(messages)));
        // Shared: the other apps read the same records. The sync thread
        // appends what the log already has, or says what replaced it.
        if let Some(mesh) = self.mesh.as_ref()
            && let Some(key) = mesh.keys.get(&doc)
        {
            mesh.link.log(key, &transcript::records(messages));
        }
    }

    /// How full `doc`'s context window is, by the same estimate the
    /// compaction threshold uses; shown on the status line as it changes.
    fn show_context(&mut self, doc: DocId, messages: &[Message]) {
        let limit = self.compactor.limit(
            &self.settings.model,
            self.entry().map_or(0, |entry| entry.context),
        );
        let share = shroom_harness::engine::compact::estimate(messages) as f64 / limit as f64;
        self.context.insert(doc, share);
    }

    /// A round of tool calls is done: save the run so far locally, so a crash
    /// or a power cut keeps it. The conversation (what the model sees) replaces
    /// the saved one; what the transcript shows waits in a side file that the
    /// next start puts into the session if this run never ends. Mid-run
    /// checkpoints stay local (other devices follow the live channel, and
    /// `finish_run` publishes the finished turn once) so mutating in-flight
    /// MCP snapshots do not append full-history `Record::Rewrite` entries to
    /// the mesh log every 15 seconds.
    fn checkpoint_run(&mut self, messages: Vec<Message>) {
        let Some(doc) = self.live_doc else {
            return;
        };
        self.show_context(doc, &messages);
        self.queue(Save::Put(doc, Slot::Log, transcript::write(&messages)));
        let body = format!("{}\n{}", Owner::me().line(), serialize(&self.live));
        self.queue(Save::Put(doc, Slot::Live, body));
        self.conversations.insert(doc, messages);
    }

    /// Runs that were cut off with their app (a crash, a power cut, a kill):
    /// what they showed goes into their session, marked stopped, so it can
    /// be read and continued (enter on an empty box). A run still going in
    /// another shroom is left to it.
    fn recover_runs(&mut self) {
        for doc in self.store.docs(Slot::Live) {
            let Some(text) = self.store.read(doc, Slot::Live) else {
                continue;
            };
            let (owner, body) = text.split_once('\n').unwrap_or((&text, ""));
            if Owner::parse(owner).is_some_and(|owner| owner.running()) {
                continue;
            }
            let known = self.client.app().docs().iter().any(|d| d.id == doc);
            if known && !body.trim().is_empty() {
                let clock = crate::clock_line(std::time::SystemTime::now());
                self.append_to(doc, &format!("{clock}{body}*(stopped)*\n\n"));
            }
            self.queue(Save::Remove(doc, Slot::Live));
        }
    }

    fn load_conversation(&self, doc: DocId) -> Option<Vec<Message>> {
        // Reading the last checkpoint means waiting for this session's own
        // queued writes (it may still be on the writer's thread); another
        // session's pending save must not hold this read up.
        self.flush_writes_for(doc);
        let text = self.store.read(doc, Slot::Log)?;
        let records = transcript::parse(&text);
        (!records.is_empty()).then(|| transcript::messages(&records))
    }

    /// Append to `doc` without leaving the session the user is looking at.
    fn append_to(&mut self, doc: DocId, text: &str) {
        let shown = self.client.app().selected().map(|selected| selected.id);
        if shown != Some(doc) {
            self.dispatch(Action::Select(doc));
        }
        self.dispatch(Action::Append(text.to_string()));
        if let Some(shown) = shown
            && shown != doc
        {
            self.dispatch(Action::Select(shown));
        }
    }

    /// The catalog entry for the chosen model, if the list knows it.
    fn entry(&self) -> Option<Entry> {
        self.catalog.find(&self.settings.model)
    }

    /// The configured compaction models that resolve, then the chat model.
    fn summarizers(&self, chat: Model) -> Vec<Summarizer> {
        let mut out: Vec<Summarizer> = self
            .settings
            .compaction
            .iter()
            .filter(|key| **key != self.settings.model)
            .filter_map(|key| {
                let entry = self.catalog.find(key)?;
                Some(Summarizer {
                    name: key.clone(),
                    model: entry.model()?,
                    window: entry.context,
                })
            })
            .collect();
        out.push(Summarizer {
            name: self.settings.model.clone(),
            model: chat,
            window: self.entry().map_or(0, |entry| entry.context),
        });
        out
    }

    fn effort(&self) -> Option<Effort> {
        self.settings
            .effort
            .or_else(|| self.entry().and_then(|entry| entry.default_effort()))
    }

    fn cycle_effort(&mut self) {
        let next = match self.entry() {
            Some(entry) => entry.next_effort(self.effort()),
            None => Some(match self.effort() {
                Some(Effort::High) => Effort::XHigh,
                Some(Effort::XHigh) => Effort::Max,
                Some(Effort::Max) => Effort::Off,
                Some(Effort::Off) => Effort::Low,
                _ => Effort::High,
            }),
        };
        match next {
            Some(effort) => {
                self.settings.effort = Some(effort);
                self.remember_model();
                self.notice = Some(format!("✓ thinking {} · next message", effort.label()));
            }
            None => self.notice = Some("this model has no thinking levels".into()),
        }
    }

    /// Start a step folding or opening by a click on its header at screen
    /// `row`: the header stays there, the body unrolls or rolls up under it.
    /// Opens a call's whole output under its row, or folds it back to one
    /// line; the call's row stays where it is on screen.
    fn toggle_output(&mut self, key: usize, row: usize) {
        let doc = self.viewed_doc();
        let open = self.outputs.entry(doc).or_default();
        if !open.remove(&key) {
            open.insert(key);
        }
        self.fold_version += 1;
        // The row clicked may be the gist under the call: pin the call's row.
        let head = self
            .hits
            .get(row.saturating_sub(1))
            .and_then(Option::as_ref)
            .is_some_and(|hit| matches!(hit, Hit::Output(k) if *k == key));
        self.folding = None;
        self.pin = Some(Pin {
            doc: self.client.app().selected().map(|doc| doc.id),
            key,
            row: if head { row - 1 } else { row },
            scroll: None,
        });
        self.invalidate_layout();
        self.picked = None;
    }

    fn fold_step(&mut self, key: usize, open: bool, row: usize) {
        let doc = self.viewed_doc();
        self.pin = Some(Pin {
            doc: self.client.app().selected().map(|doc| doc.id),
            key,
            row,
            scroll: None,
        });
        // A fold still on its way is over: this click starts from what the
        // view shows now.
        self.settle_fold();
        // Opening is the layout's state from this frame on. Closing is not:
        // the layout keeps the step open while its rows roll up, and the
        // frame that ends the fold closes it. So the rows to animate are
        // always in the layout this frame builds, whether the step is in a
        // stored turn or in the one in flight (which keeps its own layout,
        // and is laid out again on every frame of the answer).
        if open {
            self.unfolded.entry(doc).or_default().insert(key, true);
            self.fold_version += 1;
        }
        self.folding = Some(Folding { key, open });
        self.motions.enter(Anim::Fold, 0.0, 1.0, Ease::RESIZE);
        if self.motions.settled(&Anim::Fold) {
            // Reduced motion, or no frames coming: over before it started.
            self.settle_fold();
        }
        self.invalidate_layout();
        // Rows below the fold move: the selection would land on others.
        self.picked = None;
    }

    /// Ends a fold in flight now, making the change it was in the middle of:
    /// a closing step is closed for real, so the layout loses its rows.
    fn settle_fold(&mut self) {
        let Some(folding) = self.folding.take() else {
            return;
        };
        self.motions.forget(&Anim::Fold);
        if !folding.open {
            let doc = self.viewed_doc();
            self.unfolded
                .entry(doc)
                .or_default()
                .insert(folding.key, false);
            // The layout the frame was built from still has the step open.
            // The cache at the end of a frame puts that layout back, so the
            // version is what makes the next frame lay it out again.
            self.version += 1;
            self.fold_version += 1;
        }
    }

    /// The stored layout as this frame of a fold shows it: an opening
    /// step's body cut to the rows unrolled so far, a closing one's rows
    /// still there under its header. Swaps it into `laid` and returns the
    /// whole one, to be put back after the frame.
    fn folding_view(&mut self, laid: &mut Laid) -> Option<Laid> {
        // The whole layout is cloned to be put back uncut after the frame;
        // only a fold in flight mutates it, so only then pay for the copy
        // (on a long session that clone was most of every frame).
        self.folding?;
        let full = laid.clone();
        self.fold_rows(laid).then_some(full)
    }

    /// `laid`'s rows as this frame of a fold in flight shows them: a body
    /// unrolling under its header, or rolling back up into it, a row or two
    /// each frame. False when this layout does not hold the step — the turn
    /// in flight is laid out on its own, and is asked separately.
    fn fold_rows(&mut self, laid: &mut Laid) -> bool {
        let Some(folding) = self.folding else {
            return false;
        };
        let t = self.motions.value(&Anim::Fold).unwrap_or(1.0);
        let settled = self.motions.settled(&Anim::Fold) || t >= 1.0;
        let Some(&(head, _)) = laid.folds.iter().find(|(_, key)| *key == folding.key) else {
            return false;
        };
        // The step is open in this layout whichever way it is going, and the
        // rows that show are the ones it has left to show.
        let Some((body, _)) = laid.spans.iter().find(|(_, of)| *of == head).cloned() else {
            return false;
        };
        let n = body.len();
        let turn = if folding.open { t } else { 1.0 - t };
        let shown = ((turn * n as f64).round() as usize).min(n);
        let pixels = self.pixels;
        for row in &mut laid.rows[body.start..body.start + shown] {
            if pixels {
                // As `faded` in the frame: fill fading in would show as bands.
                for run in row.iter_mut() {
                    if run.paint.bg == Some(NIGHT.surface) {
                        run.paint.bg = None;
                    }
                }
            }
            motion::fade(row, NIGHT.bg, turn);
        }
        laid.splice(body.start + shown, n - shown, Vec::new());
        if settled {
            self.settle_fold();
        }
        true
    }

    fn toggle_thinking(&mut self) {
        // Scrolled up, the part at the top of the view stays there while
        // everything folds or opens around it. At the bottom the view stays
        // at the bottom.
        self.folding = None;
        self.pin = None;
        if self.scroll > 0
            && let Some(cache) = &self.cache
        {
            let (start, pad) = self.shown_from;
            let top = cache
                .laid
                .anchors
                .iter()
                .filter(|(_, row)| *row >= start)
                .min_by_key(|(_, row)| *row);
            if let Some(&(key, index)) = top
                && pad + index - start < self.viewport
            {
                self.pin = Some(Pin {
                    doc: self.client.app().selected().map(|doc| doc.id),
                    key,
                    row: pad + index - start,
                    scroll: None,
                });
            }
        }
        self.settings.details = !self.settings.details;
        self.fold_version += 1;
        // The switch wins: steps opened or closed by hand follow it again.
        self.unfolded.clear();
        self.notice = Some(if self.settings.details {
            "✓ showing all reasoning and tool calls · ctrl+o folds them".into()
        } else {
            "✓ finished work folded · ctrl+o shows it".into()
        });
        self.settings.save(&self.app);
        self.invalidate_layout();
    }

    pub fn key(&mut self, key: Key, mods: Mods) -> Outcome {
        let (key, mods) = normalize(key, mods);
        self.notice = None;
        // The job log is a dialog over everything: it takes the keys while
        // it is open.
        // A plugin's card sits over everything, the log included.
        if self.dialog.is_some() {
            match key {
                Key::Esc | Key::Enter | Key::Char('q') => self.dialog = None,
                Key::Up => self.scroll_dialog(1),
                Key::Down => self.scroll_dialog(-1),
                Key::PageUp => self.scroll_dialog(DIALOG_ROWS as isize),
                Key::PageDown => self.scroll_dialog(-(DIALOG_ROWS as isize)),
                _ => {}
            }
            return Outcome::Redraw;
        }
        if self.log.is_some() {
            match key {
                Key::Esc | Key::Enter | Key::Char('q') => self.log = None,
                Key::Up => self.scroll_log(1),
                Key::Down => self.scroll_log(-1),
                Key::PageUp => self.scroll_log(LOG_ROWS as isize),
                Key::PageDown => self.scroll_log(-(LOG_ROWS as isize)),
                Key::Home => self.scroll_log(isize::MAX),
                Key::End => self.scroll_log(isize::MIN),
                _ => {}
            }
            return Outcome::Redraw;
        }
        // The effort panel takes ←/→ and closes on Esc or Enter.
        if self.effort_open {
            match key {
                // The levels stand in a column: ↑/↓, and ←/→ as before.
                Key::Left | Key::Up => {
                    self.step_effort(-1);
                    return Outcome::Redraw;
                }
                Key::Right | Key::Down => {
                    self.step_effort(1);
                    return Outcome::Redraw;
                }
                Key::Esc | Key::Enter => {
                    self.effort_open = false;
                    return Outcome::Redraw;
                }
                _ => self.effort_open = false,
            }
        }
        if mods.ctrl {
            match key {
                Key::Char('q') => return Outcome::Quit,
                // ctrl+shift+c and ctrl+insert only ever copy.
                Key::Char('c') if mods.shift => return self.copy_selection(),
                Key::Insert => return self.copy_selection(),
                // Copies a selection; else clears the box, and twice quits (as in pi).
                Key::Char('c') => {
                    if let Some(text) = self.selected_text().filter(|_| self.mode == Mode::Chat) {
                        return self.copied(text);
                    }
                    let now = std::time::Instant::now();
                    if self.last_ctrl_c.is_some_and(|then| {
                        now.duration_since(then) < std::time::Duration::from_secs(1)
                    }) {
                        return Outcome::Quit;
                    }
                    self.last_ctrl_c = Some(now);
                    if self.mode == Mode::Chat && !self.editor.is_empty() {
                        self.editor.select_all();
                        self.editor.cut();
                    }
                    self.notice = Some("ctrl+c again to quit".into());
                    return Outcome::Redraw;
                }
                Key::Char('y') => return self.copy_last_code(),
                Key::Char('p') => {
                    self.open_palette();
                    return Outcome::Redraw;
                }
                Key::Char('s') => {
                    self.open_picker();
                    return Outcome::Redraw;
                }
                Key::Char('l') => {
                    self.open_models();
                    return Outcome::Redraw;
                }
                Key::Char('t') => {
                    self.cycle_effort();
                    return Outcome::Redraw;
                }
                Key::Char('o') => {
                    self.toggle_thinking();
                    return Outcome::Redraw;
                }
                _ => {}
            }
        }
        if key == Key::Tab && mods.shift && !mods.ctrl && self.mode == Mode::Chat {
            self.cycle_effort();
            return Outcome::Redraw;
        }
        match self.mode {
            Mode::Picker => self.picker_key(key, mods.ctrl),
            Mode::Chat => self.chat_key(key, mods),
        }
    }

    /// Every action that changes the transcript goes through here.
    fn dispatch(&mut self, action: Action) {
        let before = self.client.app().selected().map(|doc| doc.id);
        // What this app does, the others see. The two that name a document
        // are what the mesh said, and publishing those would echo them back.
        let changing = matches!(action, Action::Append(_) | Action::Truncate(_));
        let renaming = matches!(action, Action::Rename(_));
        let fresh = matches!(action, Action::New);
        let named = match &action {
            Action::AppendTo(doc, _) | Action::TruncateTo(doc, _) => Some(*doc),
            _ => None,
        };
        let closed = match &action {
            Action::Close(doc) => Some(*doc),
            _ => None,
        };
        self.client.dispatch(action);
        self.version += 1;
        let after = self.client.app().selected().map(|doc| doc.id);
        // The file's mtime catches up once the writer lands the save; until
        // then this stands in for it (see `sessions`).
        let now = std::time::SystemTime::now();
        if let Some(doc) = closed {
            self.used_at.remove(&doc);
        } else if fresh {
            if let Some(doc) = after {
                self.used_at.insert(doc, now);
                self.store.set_used(doc, now);
            }
        } else if let Some(doc) = named {
            self.used_at.insert(doc, now);
            self.store.set_used(doc, now);
        } else if changing && let Some(doc) = before {
            self.used_at.insert(doc, now);
            self.store.set_used(doc, now);
        }
        if let Some(doc) = after.filter(|doc| Some(*doc) != before) {
            // A session switch is a boundary: let the queues land
            // (settings, model picks, deletions and the log up to this
            // action) so the session being opened reads what was written.

            if let Some(previous) = before {
                self.flush_writes_for(previous);
            }
            self.restore_model(doc);
        }
        if let Some(doc) = after {
            if changing {
                self.mesh_body(doc);
            }
            if renaming {
                self.mesh_announce(doc);
            }
            if fresh && !self.hearing_new {
                let _ = self.mesh_key(doc);
                self.mesh_announce(doc);
            }
            if changing || renaming || (fresh && !self.hearing_new) {
                self.mesh_meta(doc);
            }
        }
    }

    /// Save the picked model and thinking: as the default for new sessions,
    /// and as the selected session's own.
    fn remember_model(&self) {
        self.settings.save(&self.app);
        if let Some(doc) = self.client.app().selected().map(|doc| doc.id) {
            self.save_session_model(doc);
        }
    }

    fn save_session_model(&self, doc: DocId) {
        let pick = SessionModel {
            model: self.settings.model.clone(),
            effort: self.settings.effort,
        };
        let Ok(text) = serde_json::to_string(&pick) else {
            return;
        };
        self.queue(Save::Put(doc, Slot::Model, text.clone()));
        if let Some(key) = self.mesh.as_ref().and_then(|mesh| mesh.keys.get(&doc)) {
            self.app.set(&format!("model:{key}"), &text);
            self.mesh_meta(doc);
        }
    }

    /// Switch to the model and thinking session `doc` last used, if it saved
    /// any (a new session keeps the current ones).
    fn restore_model(&mut self, doc: DocId) {
        self.flush_writes_for(doc);
        let saved = self
            .store
            .read(doc, Slot::Model)
            .and_then(|text| serde_json::from_str::<SessionModel>(&text).ok());
        if let Some(saved) = saved
            && (saved.model != self.settings.model || saved.effort != self.settings.effort)
        {
            self.settings.model = saved.model;
            self.settings.effort = saved.effort;
            self.settings.save(&self.app);
        }
    }

    /// Copy what is selected, or say there is nothing: unlike ctrl+c it
    /// never clears the box or quits.
    fn copy_selection(&mut self) -> Outcome {
        match self.selected_text().filter(|_| self.mode == Mode::Chat) {
            Some(text) => self.copied(text),
            None => {
                self.notice = Some("nothing selected to copy".into());
                Outcome::Redraw
            }
        }
    }

    fn copy_last_code(&mut self) -> Outcome {
        let body = self.client.view().transcript.join("\n");
        let Some(code) = crate::markdown::last_code_block(&body) else {
            self.notice = Some("no code block to copy".into());
            return Outcome::Redraw;
        };
        self.copied(code)
    }

    fn copied(&mut self, text: String) -> Outcome {
        let lines = text.lines().count().max(1);
        let what = if lines == 1 {
            format!("{} chars", text.chars().count())
        } else {
            format!("{lines} lines")
        };
        self.notice = Some(format!("✓ copied {what}"));
        Outcome::Copy(text)
    }

    /// The session list: most recent first, each with what it is doing,
    /// how long it is and when it was last used; the current one selected.
    fn open_picker(&mut self) {
        // No waiting for the writer here: under a busy disk its fsync can
        // take seconds, and the list must open at once. `sessions` takes the
        // newer of the file's mtime and this app's in-memory write time, so
        // a save that has not landed yet still sorts its session first.
        let sessions = self.sessions();
        let current = self.client.app().selected().map(|doc| doc.id);
        let items = self
            .session_labels(&sessions)
            .into_iter()
            .zip(&sessions)
            .map(|(label, session)| Item {
                id: session.id,
                label,
            })
            .collect();
        self.picker.set_items(items);
        self.picker.clear();
        if let Some(index) = sessions
            .iter()
            .position(|session| Some(session.id) == current)
        {
            self.picker.select(index);
        }
        self.pick = Pick::Sessions;
        self.mode = Mode::Picker;
    }

    /// Every session, most recently used first.
    fn sessions(&self) -> Vec<SessionInfo> {
        let mut sessions: Vec<SessionInfo> = self
            .client
            .app()
            .docs()
            .iter()
            .map(|doc| SessionInfo {
                id: doc.id,
                title: doc.title.clone(),
                turns: count_turns(&doc.body),
                used: {
                    let on_disk = self.store.used(doc.id);
                    match (on_disk, self.used_at.get(&doc.id).copied()) {
                        (Some(disk), Some(memory)) => Some(disk.max(memory)),
                        (disk, memory) => disk.or(memory),
                    }
                },
            })
            .collect();
        sessions.sort_by(|a, b| b.used.cmp(&a.used).then(b.id.cmp(&a.id)));
        sessions
    }

    /// `name\tstate  N turns  when`, the columns lined up across the list.
    fn session_labels(&self, sessions: &[SessionInfo]) -> Vec<String> {
        let now = std::time::SystemTime::now();
        let current = self.client.app().selected().map(|doc| doc.id);
        let rows: Vec<(String, String, String)> = sessions
            .iter()
            .map(|session| {
                let agents = self.agents.get(&session.id).map_or(0, |list| {
                    list.iter()
                        .filter(|info| info.status == Status::Running)
                        .count()
                });
                let state = if self.live_doc == Some(session.id) {
                    "● answering".to_string()
                } else if agents > 0 {
                    format!("◆ {agents} agent{}", if agents == 1 { "" } else { "s" })
                } else if self.failed == Some(session.id) {
                    "⚠ stopped".to_string()
                } else if current == Some(session.id) {
                    "current".to_string()
                } else {
                    String::new()
                };
                let turns = match session.turns {
                    0 => "empty".to_string(),
                    1 => "1 turn".to_string(),
                    n => format!("{n} turns"),
                };
                let when = session.used.map_or_else(String::new, |used| ago(used, now));
                (state, turns, when)
            })
            .collect();
        let width = |pick: fn(&(String, String, String)) -> &String| {
            rows.iter()
                .map(|row| pick(row).chars().count())
                .max()
                .unwrap_or(0)
        };
        let (sw, tw, ww) = (width(|r| &r.0), width(|r| &r.1), width(|r| &r.2));
        sessions
            .iter()
            .zip(rows)
            .map(|(session, (state, turns, when))| {
                let state = if sw == 0 {
                    String::new()
                } else {
                    format!("{state:<sw$}  ")
                };
                format!("{}\t{state}{turns:>tw$}  {when:>ww$}", session.title)
            })
            .collect()
    }

    /// Unnamed sessions get their first prompt as a name, empty unnamed ones
    /// (they hold nothing) are dropped, and the most recently used session
    /// opens: start where you left off.
    fn tidy_sessions(&mut self) {
        let docs: Vec<(DocId, String, String)> = self
            .client
            .app()
            .docs()
            .iter()
            .map(|doc| (doc.id, doc.title.clone(), doc.body.clone()))
            .collect();
        // Naming an old session must not make it look used just now:
        // renames do not touch the stored usage time.
        for (id, title, body) in &docs {
            if !is_default_title(title) {
                continue;
            }
            if body.trim().is_empty() {
                self.dispatch(Action::Close(*id));
            } else if let Some(name) = first_prompt(body) {
                self.rename(*id, &name);
            }
        }
        self.client.flush();
        // Start fresh; earlier sessions stay in the picker.
        self.dispatch(Action::New);
    }

    /// Give session `id` a name, without leaving the one on screen.
    fn rename(&mut self, id: DocId, name: &str) {
        let name: String = name.split_whitespace().collect::<Vec<_>>().join(" ");
        if name.is_empty() {
            return;
        }
        let name: String = name.chars().take(80).collect();
        // Renaming isn't using: the session keeps its place in the list.
        let shown = self.client.app().selected().map(|doc| doc.id);
        if shown != Some(id) {
            self.dispatch(Action::Select(id));
        }
        self.dispatch(Action::Rename(name));
        if let Some(shown) = shown
            && shown != id
        {
            self.dispatch(Action::Select(shown));
        }
    }

    /// The name field for session `id`; `back` returns to the session list.
    fn start_rename(&mut self, id: DocId, back: bool) {
        let title = self
            .client
            .app()
            .docs()
            .iter()
            .find(|doc| doc.id == id)
            .map(|doc| doc.title.clone())
            .unwrap_or_default();
        self.picker.set_items(Vec::new());
        self.picker.query = if is_default_title(&title) {
            String::new()
        } else {
            title
        };
        self.renaming = Some((id, back));
        self.pick = Pick::Rename;
        self.mode = Mode::Picker;
    }

    fn rename_key(&mut self, key: Key, ctrl: bool) {
        let Some((id, back)) = self.renaming else {
            self.mode = Mode::Chat;
            return;
        };
        let done = |chat: &mut Self| {
            chat.renaming = None;
            if back {
                chat.open_picker();
                let at = chat.picker.matches().iter().position(|item| item.id == id);
                if let Some(at) = at {
                    chat.picker.select(at);
                }
            } else {
                chat.mode = Mode::Chat;
            }
        };
        match key {
            Key::Enter => {
                let name = self.picker.query.trim().to_string();
                if !name.is_empty() {
                    self.rename(id, &name);
                    self.notice = Some(format!("✓ renamed to {name}"));
                }
                done(self);
            }
            Key::Esc => done(self),
            Key::Backspace | Key::Char('h') if ctrl => self.picker.backspace_word(),
            Key::Backspace => self.picker.backspace(),
            Key::Char('u') if ctrl => self.picker.clear(),
            Key::Char(character) if !ctrl => self.picker.push(character),
            _ => {}
        }
    }

    /// Models whose API key is set, from models.dev; type to filter.
    fn open_models(&mut self) {
        // First open right after start: the cached list loads in ~0.1s; wait
        // for it rather than bounce the user.
        if self.catalog.entries().is_empty()
            && let Ok(catalog) = self
                .catalogs
                .recv_timeout(std::time::Duration::from_millis(400))
        {
            self.catalog = catalog;
        }
        let mut entries = self.catalog.available();
        if entries.is_empty() {
            if self.catalog.entries().is_empty() {
                // Still loading: open it the moment it arrives (see poll).
                self.models_wanted = true;
                self.notice = Some("loading the model list…".into());
            } else {
                // No model has a key yet: ask for one right here.
                self.open_key();
                self.notice = Some("no API key yet · paste one for this model's provider".into());
            }
            return;
        }
        self.models_wanted = false;
        // Current provider first, then by provider and name.
        let current = self
            .settings
            .model
            .split('/')
            .next()
            .unwrap_or_default()
            .to_string();
        entries.sort_by_key(|entry| {
            (
                entry.provider != current,
                entry.provider.clone(),
                entry.name.clone(),
            )
        });
        self.model_keys = entries.iter().map(|entry| entry.key()).collect();
        let entry_refs: Vec<&Entry> = entries.iter().collect();
        let (labels, header) = model_labels(&entry_refs, &self.settings.compaction);
        self.model_header = header;
        let items = labels
            .into_iter()
            .enumerate()
            .map(|(index, label)| Item {
                id: index as u64,
                label,
            })
            .collect();
        self.picker.set_items(items);
        self.picker.clear();
        if let Some(index) = self
            .model_keys
            .iter()
            .position(|key| *key == self.settings.model)
        {
            self.picker.select(index);
        }
        self.pick = Pick::Models;
        self.mode = Mode::Picker;
    }

    fn open_selected(&mut self) -> Outcome {
        let Some(id) = self.picker.selected() else {
            self.mode = Mode::Chat;
            return Outcome::Redraw;
        };
        match self.pick {
            Pick::Rename | Pick::Key => {}
            Pick::Help => {}
            Pick::Rewind => {
                self.open_rewind_how(id as usize);
                return Outcome::Redraw;
            }
            Pick::RewindHow => {
                self.mode = Mode::Chat;
                if let Some(at) = self.rewind_at.take() {
                    self.rewind(at, id == 0 || id == 2, id == 0 || id == 1);
                }
                return Outcome::Redraw;
            }
            Pick::Commands | Pick::Settings => {
                self.mode = Mode::Chat;
                if std::mem::take(&mut self.slash) {
                    self.editor = Editor::default();
                }
                return match self.commands.get(id as usize).copied() {
                    Some(command) => self.run_command(command),
                    None => Outcome::Redraw,
                };
            }
            Pick::Sessions => {
                self.dispatch(Action::Select(id));
                self.scroll = 0;
            }
            Pick::Models => {
                if let Some(key) = self.model_keys.get(id as usize).cloned() {
                    self.settings.model = key;
                    // Levels differ per model; fall back to the model's default.
                    self.settings.effort = None;
                    self.remember_model();
                    let name = self
                        .entry()
                        .map_or(self.settings.model.clone(), |entry| entry.name.clone());
                    self.notice = Some(format!("✓ {name} · next message"));
                }
            }
        }
        self.mode = Mode::Chat;
        Outcome::Redraw
    }

    /// What `/name` in the box means. False leaves the text alone for the
    /// model, which is how `/usr/bin/env` stays a path.
    fn run_slash(&mut self, text: &str) -> bool {
        if let Some((spec, _args)) = command::parse(text) {
            self.run_command(spec.run);
            return true;
        }
        // A plugin's name, with whatever follows it as arguments.
        let rest = text.trim_start_matches('/');
        let (name, args) = match rest.find(char::is_whitespace) {
            Some(end) => (&rest[..end], rest[end..].trim()),
            None => (rest, ""),
        };
        self.plugin_commands = self.client.commands();
        let Some(index) = self
            .plugin_commands
            .iter()
            .position(|command| command.name == name)
        else {
            return false;
        };
        self.run_plugin(index, args);
        true
    }

    /// Runs a plugin's command and shows the card it asked for, if any.
    fn run_plugin(&mut self, index: usize, args: &str) {
        let Some(command) = self.plugin_commands.get(index).cloned() else {
            return;
        };
        let doc = self.client.app().selected().map(|doc| doc.id);
        let ctx = doc.map_or_else(String::new, |doc| {
            plugin_ctx(&self.session_key(doc), serde_json::Map::new())
        });
        let reply = match self.ext.try_lock() {
            Some(mut ext) => ext.command_in(&command.name, args, &ctx),
            None => {
                self.notice = Some(format!("/{}: plugins are busy · try again", command.name));
                return;
            }
        };
        self.stale_panel();
        let Some(mut dialog) = reply else {
            self.notice = Some(format!("/{}: nothing to show", command.name));
            return;
        };
        if let (Some(next), Some(doc)) = (dialog.send.take(), doc) {
            self.plugin_run(doc, next, false);
        }
        if !dialog.lines.is_empty() {
            dialog.lines = card_rows(&dialog.lines);
            self.dialog = Some(dialog);
            self.dialog_scroll = 0;
        }
    }

    /// The session as plugins know it: its project and id, so two projects'
    /// sessions never share a plugin's notes.
    fn session_key(&self, doc: DocId) -> String {
        let project = self
            .project
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        format!("{project}#{doc}")
    }

    /// Start a run of `doc` a plugin asked for (`auto`: on its own, after a
    /// run settled; else for a command the user ran). The transcript shows
    /// its note, not the prompt. A session that is answering reads the
    /// prompt after its current step instead.
    fn plugin_run(&mut self, doc: DocId, next: shroom_core::Continue, auto: bool) {
        if self.clock.generating() {
            match &self.steer {
                Some(inbox) if self.live_doc == Some(doc) => {
                    if let Ok(mut queue) = inbox.lock() {
                        queue.push(next.prompt);
                    }
                }
                _ => self.notice = Some("still answering · try again when it is done".into()),
            }
            return;
        }
        let mut messages = match self.conversations.get(&doc) {
            Some(messages) => messages.clone(),
            None => self
                .load_conversation(doc)
                .unwrap_or_else(|| history(&self.client.view().transcript)),
        };
        self.take_precompacted(doc, &mut messages);
        match messages.last_mut() {
            Some(last) if last.role == shroom_harness::ai::Role::User => {
                last.content.push(shroom_harness::ai::Content::Text {
                    text: format!("\n\n{}", next.prompt),
                });
            }
            _ => messages.push(Message::user(next.prompt)),
        }
        let note = Segment::Note {
            title: if next.note.trim().is_empty() {
                "a plugin continues".into()
            } else {
                next.note
            },
            summary: String::new(),
        };
        let mark = git::Mark::new("", self.body_len(doc), messages.len());
        self.failed = None;
        self.auto_run = auto;
        if self.launch(doc, messages, mark) {
            self.live = vec![note];
            self.live_version = self.live_version.wrapping_add(1);
        }
    }

    /// Ask the plugins for their panel on the next frame (their state moved).
    fn stale_panel(&self) {
        *self.panel.lock().unwrap_or_else(|err| err.into_inner()) = None;
    }

    /// The panel plugins keep above the message box for `doc`: one row a
    /// line, its leading mark in the accent, what follows a " · " dimmed.
    /// Each row carries the command a click on it runs (None: read-only).
    fn panel_rows(&self, doc: DocId, width: usize) -> Vec<(Row, Option<String>)> {
        let mut cache = self.panel.lock().unwrap_or_else(|err| err.into_inner());
        let fresh = cache.as_ref().is_some_and(|(at_doc, at, _)| {
            *at_doc == doc && at.elapsed() < std::time::Duration::from_millis(250)
        });
        if !fresh && let Some(mut ext) = self.ext.try_lock() {
            let ctx = plugin_ctx(&self.session_key(doc), serde_json::Map::new());
            *cache = Some((doc, std::time::Instant::now(), ext.panel(&ctx)));
        }
        let lines = match cache.as_ref() {
            Some((at_doc, _, lines)) if *at_doc == doc => lines.clone(),
            _ => Vec::new(),
        };
        lines
            .iter()
            .map(|(line, opens)| {
                let line = layout::clip(line, width);
                let (head, tail) = match line.find(" · ") {
                    Some(at) => (&line[..at], &line[at..]),
                    None => (line.as_str(), ""),
                };
                let mut row = Row::new();
                match head.split_once(' ') {
                    Some((mark, rest)) if !mark.chars().any(char::is_alphanumeric) => {
                        row.push(run(format!("{mark} "), ACCENT));
                        row.push(run(rest.to_string(), TEXT));
                    }
                    _ => row.push(run(head.to_string(), TEXT)),
                }
                if !tail.is_empty() {
                    row.push(run(tail.to_string(), DIM));
                }
                (row, opens.clone())
            })
            .collect()
    }

    /// The one menu: ctrl+p anywhere, `/` at the start of an empty box.
    ///
    /// Rows that can be typed show their slash name first, so the row you click
    /// and the words you type are the same command. What has no name to type
    /// — the thinking levels, the sessions themselves — is only in here.
    fn open_palette(&mut self) {
        self.slash = false;
        let mut entries: Vec<(Command, String)> = Vec::new();
        if self.clock.generating() {
            entries.push(Self::palette_row(Command::Stop));
        }
        entries.extend([
            Self::palette_row(Command::Sessions),
            Self::palette_row(Command::NewSession),
            Self::palette_row(Command::Models),
        ]);
        entries.extend(self.thinking_rows());
        entries.push(self.folding_row());
        entries.extend([
            Self::palette_row(Command::CopyCode),
            Self::palette_row(Command::Rewind),
            Self::palette_row(Command::Usage),
            Self::palette_row(Command::Compact),
            Self::palette_row(Command::Help),
            Self::palette_row(Command::Settings),
            Self::palette_row(Command::ApiKey),
            Self::palette_row(Command::ClaudeLogin),
            Self::palette_row(Command::Sidebar),
            self.density_row(),
            Self::palette_row(Command::RenameSession),
            Self::palette_row(Command::DeleteSession),
            Self::palette_row(Command::Quit),
        ]);
        // What the plugins add, after the built-in commands and before the
        // sessions: /name runs one, ctrl+p lists them.
        self.plugin_commands = self.client.commands();
        for (index, command) in self.plugin_commands.iter().enumerate() {
            entries.push((
                Command::Plugin(index),
                format!("/{}  {}", command.name, command.about),
            ));
        }
        let sessions = self.sessions();
        for (session, label) in sessions.iter().zip(self.session_labels(&sessions)) {
            entries.push((Command::Session(session.id), label));
        }
        self.menu(entries, Pick::Commands);
    }

    /// `/usage`: show the card, hide it, or bring a stale one up to date.
    fn usage_now(&mut self) {
        if self.account_shown && !self.usage_due() && !self.account_asking {
            self.account_shown = false;
            self.notice = Some("usage hidden · /usage shows it again".into());
            return;
        }
        self.usage_fetch();
    }

    /// Is the card on screen? Then its reading is refreshed every
    /// [`USAGE_REFRESH`], one ask at a time, however long the window sits
    /// open. Also true before the first reading, so the card fills in.
    fn usage_due(&self) -> bool {
        if !self.account_shown || self.account_asking {
            return false;
        }
        self.account_at
            .is_none_or(|at| at.elapsed() >= USAGE_REFRESH)
    }

    /// Ask the provider what is left of the plan or the credit, on a thread of
    /// its own (no provider answers this inside a request).
    fn usage_fetch(&mut self) {
        // The attempt counts even when it cannot start, or the tick would
        // retry it on every frame.
        self.account_at = Some(std::time::Instant::now());
        let Some(entry) = self.entry() else {
            self.notice = Some("no model chosen · ctrl+l picks one".into());
            return;
        };
        let provider = entry.provider.clone();
        let name = entry.provider_name.clone();
        if !entry.available() {
            self.notice = Some(format!("{name} has no key set · ctrl+k adds one"));
            return;
        }
        let key = entry.key_env().and_then(|name| std::env::var(name).ok());
        let out = self.worker.out.clone();
        self.account_asking = true;
        thread::spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            let usage =
                runtime.block_on(shroom_harness::ai::usage::fetch(&provider, key.as_deref()));
            let _ = out.send(Msg::Usage(usage));
        });
        // A refresh keeps whatever is on screen; only the first ask says so.
        if self.account.is_none() {
            self.notice = Some(format!("asking {name}…"));
        }
    }

    /// The account answered: rate limits with their reset times, or the credit.
    /// Shown as the corner card, not in the transcript.
    fn show_usage(&mut self, result: Result<shroom_harness::ai::usage::Usage, String>) {
        self.account_asking = false;
        match result {
            Ok(usage) => {
                // A refresh is silent: the card is already there, and the
                // status line belongs to whatever the user just did.
                if !self.account_shown {
                    self.notice = Some(usage.headline());
                }
                self.account = Some(usage);
                self.account_read = Some(std::time::Instant::now());
                self.account_at = self.account_read;
                self.account_shown = true;
            }
            // A refresh that fails keeps the card it had (the age row says how
            // old it is); only a first ask with nothing to show gives up.
            Err(why) => {
                self.notice = Some(why);
                if self.account.is_none() {
                    self.account_shown = false;
                }
            }
        }
    }

    /// The corner card, when `/usage` has shown one.
    fn usage_card(&self) -> Option<Widget> {
        if !self.account_shown {
            return None;
        }
        let usage = self.account.as_ref()?;
        let plan = usage.plan.clone().unwrap_or_default();
        let title = if plan.is_empty() {
            usage.provider.clone()
        } else {
            format!("{} · {plan}", usage.provider)
        };
        let mut rows = usage.lines();
        // Between refreshes the card says how old its reading is.
        if let Some(at) = self.account_read {
            let secs = at.elapsed().as_secs();
            if secs >= 60 {
                rows.push(format!(
                    "checked {}",
                    shroom_harness::ai::usage::words(secs * 1_000)
                ));
            }
        }
        Some(Widget { title, rows })
    }

    /// `/compact`: fold the conversation into a summary now, on a thread of
    /// its own, and swap it in when it comes back.
    ///
    /// Automatic compaction waits for 80% of the window; this is the same
    /// machinery with no threshold, for a session that got heavy before the
    /// window filled.
    fn compact_now(&mut self) {
        if self.clock.generating() {
            self.notice = Some("wait for the answer to finish".into());
            return;
        }
        let Some(doc) = self.client.app().selected().map(|doc| doc.id) else {
            return;
        };
        let Some(messages) = self
            .conversations
            .get(&doc)
            .cloned()
            .or_else(|| self.load_conversation(doc))
        else {
            self.notice = Some("nothing to compact yet".into());
            return;
        };
        // A short conversation summarised is a loss: no details, same size.
        if shroom_harness::engine::compact::estimate(&messages) < 2_000 {
            self.notice = Some("nothing to compact yet · this session is small".into());
            return;
        }
        self.spawn_compaction("manual", doc, messages);
        self.notice = Some("compacting…".into());
    }

    /// Summarize `messages` on a thread of its own and post the result back.
    /// `hash` is the fingerprint of what was summarized, so an idle summary
    /// is only used for the conversation it actually saw.
    fn spawn_compaction(&self, trigger: &'static str, doc: DocId, mut messages: Vec<Message>) {
        let model = match self.entry().and_then(|entry| entry.model()) {
            Some(model) => model,
            None => fallback_model(&self.settings.model),
        };
        let summarizers = self.summarizers(model.clone());
        let agent = Agent::new(model).context(
            self.settings.model.clone(),
            self.entry().map_or(0, |entry| entry.context),
            summarizers,
            self.compactor.clone(),
        );
        let out = self.worker.out.clone();
        thread::spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            let hash = conversation_hash(&messages);
            let outcome = runtime.block_on(async { agent.compact(&mut messages).await });
            let _ = out.send(Msg::Compacted {
                trigger,
                doc,
                hash,
                messages,
                before: outcome.before,
                after: outcome.after,
                by: outcome.by,
            });
        });
    }

    /// Nothing is running and the conversation is heavy: write the summary a
    /// compaction would need, so the next turn starts from it instead of
    /// paying for it then. Dropped if the conversation moves before that.
    fn precompute_idle(&mut self, doc: DocId) {
        if self.clock.generating() || self.precompacted.contains_key(&doc) {
            return;
        }
        let Some(messages) = self.conversations.get(&doc).cloned() else {
            return;
        };
        let limit = self.compactor.limit(
            &self.settings.model,
            self.entry().map_or(0, |entry| entry.context),
        );
        // Worth it only where the next long turn would have to compact anyway.
        let heavy = (limit as f64 * shroom_harness::engine::compact::SWAP) as u64;
        if shroom_harness::engine::compact::estimate(&messages) < heavy {
            return;
        }
        self.spawn_compaction("idle", doc, messages);
    }

    /// The summary written while `doc` was idle, if it still matches. Leaves
    /// its row in the transcript and drops a stale one.
    fn take_precompacted(&mut self, doc: DocId, messages: &mut Vec<Message>) {
        let Some(idle) = self.precompacted.remove(&doc) else {
            return;
        };
        if idle.hash != conversation_hash(messages) {
            return;
        }
        *messages = idle.messages;
        let note = compaction_note(idle.before, idle.after, &idle.by, "idle");
        let line = serialize(&[note]);
        self.append_to(doc, &line);
        self.notice = Some(format!(
            "✓ compacted while idle · {} → {} tokens",
            tokens(idle.before),
            tokens(idle.after)
        ));
    }

    /// A `/compact` came back: the conversation is shorter, and that is what
    /// the next turn sends.
    fn compacted(
        &mut self,
        trigger: &'static str,
        doc: DocId,
        hash: u64,
        messages: Vec<Message>,
        before: u64,
        after: u64,
        by: String,
    ) {
        // An idle summary is only a promise: keep it for the next turn.
        if trigger == "idle" {
            self.precompacted.insert(
                doc,
                Precompacted {
                    hash,
                    messages,
                    before,
                    after,
                    by,
                },
            );
            return;
        }
        self.show_context(doc, &messages);
        self.save_conversation(doc, &messages);
        self.conversations.insert(doc, messages);
        let note = compaction_note(before, after, &by, trigger);
        let line = serialize(&[note]);
        self.append_to(doc, &line);
        self.notice = Some(format!(
            "✓ compacted · {} → {} tokens",
            tokens(before),
            tokens(after)
        ));
    }

    /// `/settings`: how the answer is made — how much it thinks, whether the
    /// reasoning shows, who writes compaction summaries, who pays.
    ///
    /// Not the model: switching it is a choice about the whole session, not a
    /// knob, and it keeps its own key (ctrl+l) and its own row in the menu.
    /// Compaction models are here, and only here: they are a setting.
    fn open_settings(&mut self) {
        self.slash = false;
        let mut entries = self.thinking_rows();
        entries.push(self.folding_row());
        entries.push(self.density_row());
        entries.push((
            Command::CompactionModels,
            "Choose compaction models…\tctrl+k in models".into(),
        ));
        entries.extend([
            Self::palette_row(Command::ApiKey),
            Self::palette_row(Command::ClaudeLogin),
        ]);
        self.menu(entries, Pick::Settings);
    }

    /// The thinking rows: the next level up, then every level, current marked.
    fn thinking_rows(&self) -> Vec<(Command, String)> {
        let current = self.effort();
        let levels = self
            .entry()
            .map(|entry| entry.efforts.clone())
            .unwrap_or_default();
        let mut rows = vec![Self::palette_row(Command::NextEffort)];
        for level in levels {
            let mark = if Some(level) == current {
                "current"
            } else {
                ""
            };
            rows.push((
                Command::Effort(level),
                format!("Thinking: {}\t{mark}", level.label()),
            ));
        }
        rows
    }

    /// The window's density, now and what the row turns it to.
    fn density_row(&self) -> (Command, String) {
        let now = self.settings.density;
        let about = format!(
            "Density: {} → {} (window)",
            density_name(now),
            density_name(next_density(now))
        );
        Self::palette_row_about(Command::Density, &about)
    }

    /// "Fold reasoning and tool calls" or "Show …", as it reads right now.
    fn folding_row(&self) -> (Command, String) {
        let reasoning = if self.settings.details {
            "Fold"
        } else {
            "Show"
        };
        let about = format!("{reasoning} reasoning and tool calls");
        Self::palette_row_about(Command::ToggleThinking, &about)
    }

    /// Puts rows in the picker and opens it on the one after them.
    fn menu(&mut self, entries: Vec<(Command, String)>, pick: Pick) {
        self.commands = entries.iter().map(|(command, _)| *command).collect();
        let items = entries
            .into_iter()
            .enumerate()
            .map(|(index, (_, label))| Item {
                id: index as u64,
                label,
            })
            .collect();
        self.picker.set_items(items);
        self.picker.clear();
        self.pick = pick;
        self.mode = Mode::Picker;
    }

    /// A menu row for a command with a name: `/stop  Stop the answer\tesc`.
    fn palette_row(command: Command) -> (Command, String) {
        let spec = command::spec(command).expect("a menu row with no slash name");
        (command, spec.label())
    }

    /// The same, with a blurb worked out per frame.
    fn palette_row_about(command: Command, about: &str) -> (Command, String) {
        let spec = command::spec(command).expect("a menu row with no slash name");
        (command, spec.label_about(about))
    }

    fn run_command(&mut self, command: Command) -> Outcome {
        match command {
            Command::Sessions => self.open_picker(),
            Command::NewSession => self.new_session(),
            Command::RenameSession => {
                if let Some(id) = self.client.app().selected().map(|doc| doc.id) {
                    self.start_rename(id, false);
                }
            }
            Command::DeleteSession => {
                self.open_picker();
                self.confirm = self.client.app().selected().map(|doc| doc.id);
            }
            Command::Models => self.open_models(),
            Command::CompactionModels => {
                self.open_models();
                self.notice = Some("ctrl+k on a model adds or removes it ⟲".into());
            }
            Command::NextEffort => self.cycle_effort(),
            Command::Effort(effort) => {
                self.settings.effort = Some(effort);
                self.remember_model();
                self.notice = Some(format!("✓ thinking {} · next message", effort.label()));
            }
            Command::ToggleThinking => self.toggle_thinking(),
            Command::CopyCode => return self.copy_last_code(),
            Command::Stop => {
                if let Some(cancel) = &self.cancel {
                    cancel.cancel();
                }
            }
            Command::Quit => return Outcome::Quit,
            Command::Rewind => self.open_rewind(),
            Command::Usage => self.usage_now(),
            Command::Compact => self.compact_now(),
            Command::Help => self.open_help(),
            Command::Settings => self.open_settings(),
            Command::ApiKey => self.open_key(),
            Command::ClaudeLogin => return self.open_claude_login(),
            Command::Sidebar => self.toggle_sidebar(),
            Command::Density => self.cycle_density(),
            Command::Plugin(index) => self.run_plugin(index, ""),
            Command::Session(id) => {
                self.dispatch(Action::Select(id));
                self.scroll = 0;
            }
        }
        Outcome::Redraw
    }

    /// Every key and what the marks on screen mean, searchable (f1).
    fn open_help(&mut self) {
        let lines: [(&str, &str); 31] = [
            ("Send the message", "enter"),
            ("New line in the message", "shift+enter · ctrl+j"),
            ("Move or select by word", "ctrl+← → · ctrl+shift+← →"),
            (
                "Delete a word; cut the selection",
                "ctrl+bksp ctrl+del · shift+del",
            ),
            ("Copy only; paste", "ctrl+shift+c ctrl+ins · shift+ins"),
            ("Earlier prompts of this session", "alt+↑ alt+↓"),
            (
                "Lists: page, first, last, clear the filter",
                "pgup pgdn home end ctrl+u",
            ),
            ("Paste the primary selection (terminal)", "middle click"),
            ("Hide the usage card", "/usage · click ×"),
            ("Stop the answer", "esc"),
            ("Rewind to an earlier prompt", "esc esc"),
            ("All commands, or / to type one", "ctrl+p"),
            ("Switch session", "ctrl+s"),
            ("New session", "ctrl+n"),
            ("Rename this session", "f2"),
            ("Switch model", "ctrl+l"),
            ("Thinking level", "shift+tab"),
            ("Show or fold reasoning and tool calls", "ctrl+o"),
            ("Enter an API key", "ctrl+k"),
            ("Show or hide the sidebar (window)", "ctrl+b"),
            ("Copy the last code block", "ctrl+y"),
            ("Zoom in, out, reset (window)", "ctrl+= ctrl+- ctrl+0"),
            ("Quit", "ctrl+q · ctrl+c twice"),
            ("▸ finished work, folded: click opens", "▸"),
            ("✓ ✗ a tool call succeeded or failed", "✓ ✗"),
            ("◆ a subagent: a separate run working on a subtask", "◆"),
            ("✎ files this answer changed", "✎"),
            ("✻ the model thinking", "✻"),
            ("▣ an image; in the model list: it can see images", "▣"),
            ("⟲ a model that writes compaction summaries", "⟲"),
            ("context % used: how full the model's memory is", "context"),
        ];
        let items = lines
            .iter()
            .enumerate()
            .map(|(index, (what, keys))| Item {
                id: index as u64,
                label: format!("{what}\t{keys}"),
            })
            .collect();
        self.picker.set_items(items);
        self.picker.clear();
        self.pick = Pick::Help;
        self.mode = Mode::Picker;
    }

    /// The API key field for the current model's provider (ctrl+k). Saved
    /// in the data dir's `keys.env`, used from the next message on.
    fn open_key(&mut self) {
        let name = self
            .entry()
            .and_then(|entry| entry.env.first().cloned())
            .unwrap_or_else(|| match self.settings.model.split_once('|') {
                Some(_) => "SHROOM_KEY".to_string(),
                None => format!(
                    "{}_API_KEY",
                    self.settings
                        .model
                        .split('/')
                        .next()
                        .unwrap_or("DEEPSEEK")
                        .to_uppercase()
                        .replace('-', "_")
                ),
            });
        self.picker.set_items(Vec::new());
        self.picker.clear();
        self.entering_key = Some(name);
        self.key_wanted = false;
        self.pick = Pick::Key;
        self.mode = Mode::Picker;
    }

    /// Sign in to a Claude subscription, as pi's `/login anthropic`: the
    /// browser opens the sign-in page, the key field takes the code it shows.
    fn open_claude_login(&mut self) -> Outcome {
        let login = match shroom_harness::ai::claude::login() {
            Ok(login) => login,
            Err(err) => {
                self.notice = Some(err);
                return Outcome::Redraw;
            }
        };
        let url = PathBuf::from(&login.url);
        self.claude_login = Some(Arc::new(login));
        self.open_key();
        Outcome::Open(url)
    }

    /// Trade the pasted code for tokens off the UI thread; `poll` reports.
    fn finish_claude_login(&mut self, login: Arc<shroom_harness::ai::claude::Login>, code: String) {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|err| err.to_string())
                .and_then(|runtime| runtime.block_on(login.finish(&code)));
            let _ = tx.send(result);
        });
        self.claude_done = Some(rx);
        self.notice = Some("◌ logging in to Claude…".into());
    }

    fn key_field(&mut self, key: Key, ctrl: bool) {
        match key {
            Key::Enter => {
                let value = self.picker.query.trim().to_string();
                if let Some(login) = self.claude_login.take() {
                    self.entering_key = None;
                    if !value.is_empty() {
                        self.finish_claude_login(login, value);
                    }
                    self.picker.clear();
                    self.mode = Mode::Chat;
                    return;
                }
                if let Some(name) = self.entering_key.take()
                    && !value.is_empty()
                {
                    self.notice = Some(match save_key(&self.app, &name, &value) {
                        Ok(()) => format!("✓ {name} saved · used from the next message"),
                        Err(err) => format!("could not save the key: {err}"),
                    });
                }
                self.picker.clear();
                self.mode = Mode::Chat;
            }
            Key::Esc => {
                self.entering_key = None;
                self.claude_login = None;
                self.picker.clear();
                self.mode = Mode::Chat;
            }
            Key::Backspace | Key::Char('h') if ctrl => self.picker.backspace_word(),
            Key::Backspace => self.picker.backspace(),
            Key::Char('u') if ctrl => self.picker.clear(),
            Key::Char(character) if !ctrl => self.picker.push(character),
            _ => {}
        }
    }

    /// The window's next density: compact, then default, then comfortable;
    /// remembered.
    fn cycle_density(&mut self) {
        self.settings.density = next_density(self.settings.density);
        self.settings.save(&self.app);
        self.notice(format!("✓ density {}", density_name(self.settings.density)));
    }

    /// Show or hide the window's session sidebar (ctrl+b); remembered.
    fn toggle_sidebar(&mut self) {
        self.settings.sidebar = !self.settings.sidebar;
        self.settings.save(&self.app);
    }

    /// A narrower content column (the window sets prose in a wider font).
    pub fn with_column(mut self, cells: usize) -> Self {
        self.column = cells.max(40);
        self
    }

    /// Caret to byte `at` of the prompt row on screen row `row`, for pixel
    /// clients that hit-test the proportional text themselves; `count` and
    /// `shift` as in [`Chat::click`].
    pub fn click_text(&mut self, row: usize, at: usize, count: usize, shift: bool) {
        let Some(spot) = self.input_map.iter().find(|spot| spot.screen_row == row) else {
            return;
        };
        let at = (spot.start + at).min(spot.end);
        self.notice = None;
        if self.mode != Mode::Chat {
            self.mode = Mode::Chat;
        }
        match count {
            1 => self.editor.move_to(at, shift),
            2 => self.editor.select_word_at(at),
            _ => self.editor.select_line_at(at),
        }
        self.dragging = true;
    }

    /// Drag the prompt selection to byte `at` of screen row `row` (rows
    /// past the box clamp to its first or last).
    pub fn drag_text(&mut self, row: usize, at: usize) -> bool {
        if !self.dragging {
            return false;
        }
        let (Some(first), Some(last)) = (self.input_map.first(), self.input_map.last()) else {
            return false;
        };
        let row = row.clamp(first.screen_row, last.screen_row);
        let Some(spot) = self.input_map.iter().find(|spot| spot.screen_row == row) else {
            return false;
        };
        let at = (spot.start + at).min(spot.end);
        let before = (self.editor.cursor(), self.editor.selection());
        self.editor.move_to(at, true);
        before != (self.editor.cursor(), self.editor.selection())
    }

    /// Byte span of the prompt row on screen row `row` (to hit-test it).
    pub fn input_span(&self, row: usize) -> Option<(usize, usize)> {
        self.input_map
            .iter()
            .find(|spot| spot.screen_row == row)
            .map(|spot| (spot.start, spot.end))
    }

    /// The prompt's text (pixel clients hit-test their own rows of it).
    pub fn input_text(&self) -> &str {
        self.editor.text()
    }

    /// Stop the answer in flight (the window's stop button).
    pub fn stop(&mut self) {
        if let Some(cancel) = &self.cancel {
            cancel.cancel();
        }
    }

    /// A list or dialog is open.
    pub fn picking(&self) -> bool {
        self.mode == Mode::Picker
    }

    /// The model's display name (a custom endpoint: its model id).
    fn model_name(&self) -> String {
        match self.entry() {
            Some(entry) => entry.name.clone(),
            None => match self.settings.model.split_once('|') {
                Some((_, id)) => id.to_string(),
                None => self
                    .settings
                    .model
                    .rsplit('/')
                    .next()
                    .unwrap_or_default()
                    .to_string(),
            },
        }
    }

    /// Put starter `index` of the empty screen in the prompt.
    pub fn use_starter(&mut self, index: usize) {
        if let Some(text) = STARTERS.get(index) {
            self.editor = Editor::default();
            self.editor.insert(text);
        }
    }

    /// Run a status hint as if its keys were pressed (`ctrl+p commands`).
    pub fn press(&mut self, hint: &str) -> Outcome {
        match binding(hint) {
            Some((key, mods)) => self.key(key, mods),
            None => Outcome::Redraw,
        }
    }

    /// Open session `id` (the window's sidebar).
    pub fn open_session(&mut self, id: DocId) {
        self.dispatch(Action::Select(id));
        self.scroll = 0;
        self.mode = Mode::Chat;
    }

    /// What the empty screen shows, for session `doc` when it has no turns.
    fn welcome(&self) -> Option<Welcome> {
        let doc = self.client.app().selected()?;
        if !doc.body.trim().is_empty() || self.live_doc == Some(doc.id) {
            return None;
        }
        let cwd = self.cwd();
        let model = self.model_name();
        let missing_key = match self.entry() {
            Some(entry) if !entry.available() => entry.env.first().cloned(),
            _ => None,
        };
        Some(Welcome {
            folder: home_short(&cwd),
            branch: git::branch(&cwd),
            model,
            missing_key,
            starters: STARTERS.iter().map(|s| s.to_string()).collect(),
        })
    }

    /// The empty screen as rows, for the terminal (the window draws its own).
    fn welcome_rows(welcome: &Welcome, width: usize) -> Vec<Row> {
        let mut rows = vec![
            vec![run("shroom", ACCENT.bold())],
            Row::new(),
            vec![run("Working in ", DIM), run(welcome.folder.clone(), TEXT)],
        ];
        if let Some(branch) = &welcome.branch {
            rows.push(vec![run("Branch     ", DIM), run(branch.clone(), TEXT)]);
        }
        rows.push(vec![
            run("Model      ", DIM),
            run(welcome.model.clone(), TEXT),
        ]);
        if let Some(key) = &welcome.missing_key {
            rows.push(vec![
                run("           ", DIM),
                run(
                    format!("no key set ({key}) · ctrl+k enters one"),
                    Paint::fg(NIGHT.code),
                ),
            ]);
        }
        rows.push(Row::new());
        rows.push(vec![run("Try", DIM)]);
        for starter in &welcome.starters {
            rows.push(vec![
                run("  ", DIM),
                run(layout::clip(starter, width.saturating_sub(2)), TEXT.sans()),
            ]);
        }
        rows.push(Row::new());
        rows.push(vec![run("f1 lists every key", DIM)]);
        rows
    }

    fn project_tag(&self) -> String {
        project_tag(&self.project)
    }

    fn agent_scope(&self, doc: DocId) -> String {
        format!("{}#{doc}", self.project_tag())
    }

    fn agy_home(&self, doc: DocId) -> PathBuf {
        self.data_dir
            .join("mycelium")
            .join("agy")
            .join(self.project_tag())
            .join(doc.to_string())
    }

    /// Where session `doc`'s rewind marks and file snapshots are kept.
    fn checkpoints(&self, doc: DocId) -> PathBuf {
        self.data_dir
            .join("mycelium")
            .join("checkpoints")
            .join(self.project_tag())
            .join(doc.to_string())
    }

    /// The session's prompts, newest first, each with how many files its
    /// turn changed and when: the list to rewind from.
    fn open_rewind(&mut self) {
        let Some(doc) = self.client.app().selected().map(|doc| doc.id) else {
            return;
        };
        let marks = git::marks(&self.checkpoints(doc));
        if marks.is_empty() {
            self.notice =
                Some("nothing to rewind yet · rewind goes back to before a prompt".into());
            return;
        }
        let now = std::time::SystemTime::now();
        let items = marks
            .iter()
            .enumerate()
            .rev()
            .map(|(index, mark)| {
                let prompt = match mark.prompt.lines().next().unwrap_or_default().trim() {
                    "" => "(continue)".to_string(),
                    line => line.chars().take(70).collect(),
                };
                let files = match (&mark.changed, &mark.before) {
                    (Some(changed), _) if changed.is_empty() => "no files".to_string(),
                    (Some(changed), _) if changed.len() == 1 => "1 file".to_string(),
                    (Some(changed), _) => format!("{} files", changed.len()),
                    (None, Some(_)) => "files ?".to_string(),
                    (None, None) => String::new(),
                };
                let when = ago(
                    std::time::UNIX_EPOCH + std::time::Duration::from_secs(mark.at),
                    now,
                );
                Item {
                    id: index as u64,
                    label: format!("{prompt}\t{files}  {when}"),
                }
            })
            .collect();
        self.picker.set_items(items);
        self.picker.clear();
        self.pick = Pick::Rewind;
        self.mode = Mode::Picker;
    }

    /// What to restore, going back to before prompt `at` (Claude Code's
    /// choices). The code ones only when those turns changed files.
    fn open_rewind_how(&mut self, at: usize) {
        let Some(doc) = self.client.app().selected().map(|doc| doc.id) else {
            return;
        };
        let marks = git::marks(&self.checkpoints(doc));
        let Some(mark) = marks.get(at) else {
            self.mode = Mode::Chat;
            return;
        };
        let files: Option<usize> = mark.before.as_ref().map(|_| {
            marks[at..]
                .iter()
                .map(|mark| mark.changed.as_ref().map_or(1, Vec::len))
                .sum()
        });
        let mut items = Vec::new();
        if files.is_some_and(|n| n > 0) {
            items.push((0, "Restore code and conversation"));
        }
        items.push((1, "Restore conversation"));
        if files.is_some_and(|n| n > 0) {
            items.push((2, "Restore code"));
        }
        items.push((3, "Never mind"));
        self.picker.set_items(
            items
                .into_iter()
                .map(|(id, label)| Item {
                    id,
                    label: label.to_string(),
                })
                .collect(),
        );
        self.picker.clear();
        self.rewind_at = Some(at);
        self.pick = Pick::RewindHow;
        self.mode = Mode::Picker;
    }

    /// Go back to before prompt `at`: the files its turns (and later ones)
    /// changed, and/or the chat. Files nobody touched in those turns stay as
    /// they are (the user's own edits survive). The chat's prompt comes back
    /// into the box to edit and send again.
    fn rewind(&mut self, at: usize, code: bool, chat: bool) {
        let Some(doc) = self.client.app().selected().map(|doc| doc.id) else {
            return;
        };
        if self.clock.generating() {
            self.notice = Some("still answering · stop it first (esc)".into());
            return;
        }
        let writing = self.agents.get(&doc).is_some_and(|list| {
            list.iter()
                .any(|info| info.status == Status::Running && info.write && info.worktree.is_none())
        });
        if writing && code {
            self.notice =
                Some("a subagent is changing files · wait for it or stop it first".into());
            return;
        }
        let dir = self.checkpoints(doc);
        let mut marks = git::marks(&dir);
        let Some(mark) = marks.get(at).cloned() else {
            return;
        };
        let mut done = Vec::new();
        if code {
            match git::rewind(&dir, &self.cwd(), &marks, at) {
                Ok(0) => done.push("no files to restore".to_string()),
                Ok(1) => done.push("1 file restored".to_string()),
                Ok(n) => done.push(format!("{n} files restored")),
                Err(why) => {
                    self.notice = Some(format!("can't restore the files: {why}"));
                    return;
                }
            }
        }
        if chat {
            self.dispatch(Action::Truncate(mark.body));
            // The exact conversation up to that prompt when it still lines
            // up (compaction may have folded it), else rebuilt from the text.
            let messages = self
                .conversations
                .get(&doc)
                .cloned()
                .or_else(|| self.load_conversation(doc))
                .filter(|messages| {
                    messages.get(mark.messages).is_some_and(|next| {
                        next.role == shroom_harness::ai::Role::User
                            && next.text().trim_start().starts_with(mark.prompt.trim())
                    })
                })
                .map(|mut messages| {
                    messages.truncate(mark.messages);
                    messages
                })
                .unwrap_or_else(|| history(&self.client.view().transcript));
            self.save_conversation(doc, &messages);
            self.conversations.insert(doc, messages);
            self.failed = None;
            self.context.remove(&doc);
            marks.truncate(at);
            git::save_marks(&dir, &marks);
            self.editor = Editor::default();
            self.editor.insert(&mark.prompt);
            self.scroll = 0;
            self.refade = true;
            done.push("chat back to before that prompt".to_string());
        }
        self.notice = Some(format!("✓ {}", done.join(" · ")));
    }

    /// Delete a session for good: its transcript, saved conversation and
    /// subagents. The last one is replaced by a fresh session.
    fn delete_session(&mut self, id: DocId) {
        if self.live_doc == Some(id)
            && let Some(cancel) = &self.cancel
        {
            cancel.cancel();
        }
        self.conversations.remove(&id);
        let scope = self.agent_scope(id);
        // Its agy sessions (the chat's and its subagents') hold processes.
        shroom_harness::ai::agy::close(&shroom_harness::engine::agents::chat_lane(&scope));
        for (other, &doc) in &self.scope_docs {
            if doc == id && other != &scope {
                shroom_harness::ai::agy::close(&shroom_harness::engine::agents::chat_lane(other));
            }
        }
        self.scope_docs.retain(|_, doc| *doc != id);
        self.context.remove(&id);
        self.precompacted.remove(&id);
        self.agents.remove(&id);
        for key in self
            .app
            .keys_with_prefix(&format!("agent/{scope}/"))
            .unwrap_or_default()
        {
            self.app.remove(&key);
        }
        let _ = std::fs::remove_dir_all(self.checkpoints(id));
        let _ = std::fs::remove_dir_all(self.agy_home(id));
        // Legacy cleanup: old file-backed subagents are removed too.
        let _ = std::fs::remove_dir_all(self.project.join("agents").join(id.to_string()));
        self.queue(Save::Remove(id, Slot::Log));
        self.queue(Save::Remove(id, Slot::Model));
        // Unshared: the other apps keep their copy, this one asks for none.
        self.store.remove(id, Slot::Shared);
        self.store.remove_used(id);
        if let Some(mesh) = self.mesh.as_mut()
            && let Some(key) = mesh.keys.remove(&id)
        {
            self.app.remove(&format!("model:{key}"));
            self.pending_models.remove(&key);
            mesh.docs.remove(&key);
        }
        self.dispatch(Action::Close(id));
        if self.client.app().selected().is_none() {
            self.dispatch(Action::New);
        }
        self.scroll = 0;
    }

    /// The session works in `cwd` from now on (a `cd` in a program, see
    /// docs/WORKDIR.md): the app's header and next runs read the new
    /// directory, the session's files move to that directory's project, and
    /// the client reloads from it, so the sidebar shows where it lives now.
    fn switch_project(&mut self, cwd: &std::path::Path) {
        if let Err(err) = std::env::set_current_dir(cwd) {
            self.notice = Some(format!("could not work in {}: {err}", cwd.display()));
            return;
        }
        let key = project_key(cwd);
        if self.project.file_name().and_then(|name| name.to_str()) == Some(key.as_str()) {
            self.stale_panel();
            return;
        }
        let target = self.data_dir.join("projects").join(&key);
        if let Err(err) = shroom_mesh::migrate_project(&self.local, &target) {
            eprintln!("shroom: could not migrate target project files: {err}");
        }
        let doc = self
            .live_doc
            .or_else(|| self.client.app().selected().map(|doc| doc.id));
        let moved = doc.map(|doc| self.move_session(doc, &target));
        self.project = target;
        if let Err(err) = shroom_mesh::migrate_project(&self.local, &self.project) {
            eprintln!("shroom: could not migrate project files: {err}");
        }
        let session_store = self.local.store(&self.project);
        self.store = Arc::new(session_store.clone());
        self.client.rebind(Docs::new(session_store));
        if let Some(doc) = moved {
            self.dispatch(Action::Select(doc));
        }
        self.invalidate_layout();
        self.stale_panel();
        self.notice = Some(format!("moved to {}", home_short(cwd)));
    }

    /// Move session `doc` into project `target`: its document and its
    /// conversation, under its own id when that is free, else the next one
    /// (ids are per project).
    fn move_session(&mut self, doc: DocId, target: &std::path::Path) -> DocId {
        // Queued saves and file work land before the copy reads them.
        self.client.flush();

        self.flush_writes();
        if let Err(err) = shroom_mesh::migrate_project(&self.local, &self.project) {
            eprintln!("shroom: could not migrate old project files: {err}");
        }
        let target_store = self.local.store(target);
        let current_store = self.local.store(&self.project);
        let id = self.free_id(&target_store, doc);
        if let Ok(Some((mut moved_doc, _))) = read_stored_doc(&current_store, doc) {
            moved_doc.id = id;
            if let Ok(text) = serde_json::to_string(&moved_doc) {
                let _ = target_store.write_checked(id, Slot::Document, &text);
            }
            let _ = remove_stored_doc(&current_store, doc);
        } else if let Some(text) = current_store.read(doc, Slot::Document) {
            // The document carries its id: a moved session says where it is.
            let updated = match serde_json::from_str::<serde_json::Value>(&text) {
                Ok(mut value) => {
                    value["id"] = serde_json::json!(id);
                    serde_json::to_string(&value).unwrap_or_else(|_| text.clone())
                }
                Err(_) => text.clone(),
            };
            let _ = target_store.write_checked(id, Slot::Document, &updated);
            current_store.remove(doc, Slot::Document);
        } else if let Some(text) = self
            .document(doc)
            .and_then(|d| serde_json::to_string(d).ok())
        {
            let _ = target_store.write_checked(id, Slot::Document, &text);
        }
        if let Some(at) = current_store.used(doc) {
            target_store.set_used(id, at);
            current_store.remove_used(doc);
        }
        for slot in [Slot::Live, Slot::Log, Slot::Shared, Slot::Model] {
            if let Some(text) = current_store.read(doc, slot) {
                let _ = target_store.write_checked(id, slot, &text);
                current_store.remove(doc, slot);
            }
        }
        if id != doc {
            self.rekey(doc, id);
        }
        id
    }

    /// `doc`'s id in `store`: its own when nothing there has it, else the
    /// next id no session there uses.
    fn free_id(&self, store: &shroom_mesh::SessionStore, doc: DocId) -> DocId {
        let taken = |id: DocId| {
            [
                Slot::Document,
                Slot::Live,
                Slot::Log,
                Slot::Shared,
                Slot::Model,
            ]
            .into_iter()
            .any(|slot| store.read(id, slot).is_some())
        };
        if !taken(doc) {
            return doc;
        }
        let mut next = doc;
        while taken(next) {
            next += 1;
        }
        next
    }

    /// A session's id changed: everything kept for it follows, and messages
    /// from a run started before the move are read under the new one.
    fn rekey(&mut self, from: DocId, to: DocId) {
        fn moved<T>(map: &mut HashMap<DocId, T>, from: DocId, to: DocId) {
            if let Some(value) = map.remove(&from) {
                map.insert(to, value);
            }
        }
        moved(&mut self.context, from, to);
        moved(&mut self.agents, from, to);
        moved(&mut self.auto_runs, from, to);
        moved(&mut self.unfolded, from, to);
        moved(&mut self.outputs, from, to);
        moved(&mut self.conversations, from, to);
        moved(&mut self.precompacted, from, to);
        let live = std::mem::take(&mut self.agent_live);
        self.agent_live = live
            .into_iter()
            .map(|((doc, name), value)| {
                let doc = if doc == from { to } else { doc };
                ((doc, name), value)
            })
            .collect();
        if self.confirm == Some(from) {
            self.confirm = Some(to);
        }
        if self.failed == Some(from) {
            self.failed = Some(to);
        }
        if self.live_doc == Some(from) {
            self.live_doc = Some(to);
        }
        if let Ok(mut panel) = self.panel.lock()
            && panel.as_ref().is_some_and(|(doc, _, _)| *doc == from)
        {
            *panel = None;
        }
        if let Some(mesh) = self.mesh.as_mut() {
            if let Some(key) = mesh.keys.remove(&from) {
                mesh.keys.insert(to, key);
            }
            for doc in mesh.docs.values_mut() {
                if *doc == from {
                    *doc = to;
                }
            }
        }
        for doc in self.scope_docs.values_mut() {
            if *doc == from {
                *doc = to;
            }
        }
        self.renamed.insert(from, to);
    }

    /// Where a session lives now, when a `cd` moved it to another id.
    fn renamed(&self, doc: DocId) -> DocId {
        self.renamed.get(&doc).copied().unwrap_or(doc)
    }

    /// Add the selected model to the compaction models, or take it out.
    fn toggle_compaction(&mut self) {
        let Some(id) = self.picker.selected() else {
            return;
        };
        let Some(key) = self.model_keys.get(id as usize).cloned() else {
            return;
        };
        let list = &mut self.settings.compaction;
        let added = match list.iter().position(|known| *known == key) {
            Some(at) => {
                list.remove(at);
                false
            }
            None => {
                list.push(key.clone());
                true
            }
        };
        self.settings.save(&self.app);
        // Order numbers shift for every model in the list.
        let entries: Option<Vec<Entry>> = self
            .model_keys
            .iter()
            .map(|key| self.catalog.find(key))
            .collect();
        if let Some(entries) = entries {
            let entry_refs: Vec<&Entry> = entries.iter().collect();
            let (labels, header) = model_labels(&entry_refs, &self.settings.compaction);
            self.model_header = header;
            for (index, label) in labels.into_iter().enumerate() {
                self.picker.relabel(index as u64, label);
            }
        }
        let name = self
            .catalog
            .find(&key)
            .map_or(key.clone(), |entry| entry.name.clone());
        self.notice = Some(if added {
            format!(
                "✓ {name} compacts context (⟲{})",
                self.settings.compaction.len()
            )
        } else {
            format!("✓ {name} no longer compacts")
        });
    }

    /// A fresh session; an empty one is reused, so they never pile up.
    fn new_session(&mut self) {
        let empty = |doc: &shroom_core::Doc| doc.body.trim().is_empty();
        if self.client.app().selected().is_some_and(empty) {
            self.notice = Some("this session is still empty · type to start".into());
            return;
        }
        match self
            .client
            .app()
            .docs()
            .iter()
            .find(|doc| empty(doc))
            .map(|doc| doc.id)
        {
            Some(id) => self.dispatch(Action::Select(id)),
            None => self.dispatch(Action::New),
        }
        self.editor = Editor::default();
        self.scroll = 0;
    }

    fn picker_key(&mut self, key: Key, ctrl: bool) -> Outcome {
        if self.pick == Pick::Rename {
            self.rename_key(key, ctrl);
            return Outcome::Redraw;
        }
        if self.pick == Pick::Key {
            self.key_field(key, ctrl);
            return Outcome::Redraw;
        }
        // Waiting for "delete this session?": y deletes, anything else keeps it.
        if let Some(id) = self.confirm.take() {
            if key == Key::Char('y') && !ctrl {
                // The picker reopens on the session now shown, filter kept.
                let query = self.picker.query.clone();
                self.delete_session(id);
                self.open_picker();
                self.picker.query = query;
                let shown = self.client.app().selected().map(|doc| doc.id);
                let matches = self.picker.matches();
                if let Some(at) = matches.iter().position(|item| Some(item.id) == shown) {
                    self.picker.select(at);
                }
                self.notice = Some("✓ session deleted".into());
            }
            return Outcome::Redraw;
        }
        match key {
            Key::Esc => self.mode = Mode::Chat,
            Key::Up => self.picker.move_by(-1),
            Key::Down => self.picker.move_by(1),
            Key::PageUp => self.picker.move_by(-(PICKER_ROWS as isize)),
            Key::PageDown => self.picker.move_by(PICKER_ROWS as isize),
            Key::Home => self.picker.select(0),
            Key::End => self.picker.select(usize::MAX),
            Key::Char('u') if ctrl => {
                if self.slash {
                    self.editor = Editor::default();
                    self.slash_gone();
                } else {
                    self.picker.clear();
                }
            }
            Key::Backspace | Key::Char('h') if ctrl && !self.slash => self.picker.backspace_word(),
            Key::Backspace | Key::Char('h') if self.slash && (key == Key::Backspace || ctrl) => {
                // The name is typed in the box like any line, so it can grow
                // arguments; the menu follows it.
                self.editor.backspace(ctrl);
                if self.editor.is_empty() {
                    self.slash_gone();
                } else {
                    self.slash_filter();
                }
            }
            Key::Backspace => self.picker.backspace(),
            Key::Enter => return self.open_selected(),
            Key::Delete => self.confirm = self.picked_session(),
            // F2 renames, as in every file manager; ctrl+r too.
            Key::F(2) | Key::Char('r') if key == Key::F(2) || ctrl => {
                if let Some(id) = self.picked_session() {
                    self.start_rename(id, self.pick == Pick::Sessions);
                }
            }
            Key::Char('k') if ctrl && self.pick == Pick::Models => self.toggle_compaction(),
            Key::Char('n') if ctrl => {
                self.new_session();
                self.mode = Mode::Chat;
            }
            Key::Char(character) if !ctrl && self.slash => {
                self.editor.insert(character.encode_utf8(&mut [0; 4]));
                // Only a name goes in the menu: a space or a path's slash is
                // the start of arguments, which the box holds as typed and
                // the menu has nothing to say about.
                if character.is_ascii_alphanumeric() || character == '-' {
                    self.slash_filter();
                } else {
                    self.slash_gone();
                }
            }
            Key::Char(character) if !ctrl => self.picker.push(character),
            _ => {}
        }
        Outcome::Redraw
    }

    /// The `/` typed at the start of an empty box is the menu's; the box
    /// keeps it, so a path or a command with arguments can still be typed
    /// out whole.
    fn slash_typed(&mut self) {
        self.open_palette();
        self.slash = true;
        self.slash_filter();
    }

    /// The menu is done with the box: what follows is a line being typed.
    fn slash_gone(&mut self) {
        self.slash = false;
        self.mode = Mode::Chat;
        self.picker.clear();
    }

    /// The `/` menu filters on the name being typed, the first word after
    /// the slash, and leaves what follows it alone: arguments are the
    /// command's business, and the box shows them as they are typed.
    fn slash_filter(&mut self) {
        let text = self.editor.text();
        let name: String = text
            .trim_start_matches('/')
            .chars()
            .take_while(|character| character.is_ascii_alphanumeric() || *character == '-')
            .collect::<String>()
            .to_ascii_lowercase();
        self.picker.clear();
        for character in name.chars() {
            self.picker.push(character);
        }
    }

    /// The session under the picker's highlight, in the sessions picker or
    /// on a session entry of the palette.
    fn picked_session(&self) -> Option<DocId> {
        let id = self.picker.selected()?;
        match self.pick {
            Pick::Sessions => Some(id),
            Pick::Commands => match self.commands.get(id as usize)? {
                Command::Session(doc) => Some(*doc),
                _ => None,
            },
            Pick::Models
            | Pick::Rename
            | Pick::Rewind
            | Pick::RewindHow
            | Pick::Help
            | Pick::Key
            | Pick::Settings => None,
        }
    }

    /// Browser-textarea editing; arrows past the first/last line scroll chat.
    fn chat_key(&mut self, key: Key, mods: Mods) -> Outcome {
        let Mods { ctrl, shift, alt } = mods;
        // Any other key keeps the recalled prompt as typed text.
        if !(alt && matches!(key, Key::Up | Key::Down)) {
            self.recalled = None;
        }
        let page = self.viewport.max(1) as isize;
        let editor = &mut self.editor;
        match key {
            Key::Char('n') if ctrl => self.new_session(),
            // Deleting asks first, in the session list (y deletes).
            Key::Char('w') if ctrl => {
                if let Some(id) = self.client.app().selected().map(|doc| doc.id) {
                    self.open_picker();
                    self.confirm = Some(id);
                }
            }
            Key::F(2) | Key::Char('r') if key == Key::F(2) || ctrl => {
                if let Some(id) = self.client.app().selected().map(|doc| doc.id) {
                    self.start_rename(id, false);
                }
            }
            Key::F(1) => self.open_help(),
            Key::Char('k') if ctrl => self.open_key(),
            Key::Char('b') if ctrl => self.toggle_sidebar(),
            Key::Char('a') if ctrl => self.editor.select_all(),
            Key::Char('z') if ctrl && shift => editor.redo(),
            Key::Char('z') if ctrl => editor.undo(),
            Key::Char('x') if ctrl => {
                if let Some(text) = editor.cut() {
                    return self.copied(text);
                }
            }
            // shift+delete cuts a selection (the CUA key); without one it deletes.
            Key::Delete if shift && !ctrl && !alt && editor.selection().is_some() => {
                if let Some(text) = editor.cut() {
                    return self.copied(text);
                }
            }
            // Word motions as readline has them: what macOS terminals send
            // for option+←/→, and alt+d deletes the next word.
            Key::Char('b' | 'B') if alt && !ctrl => {
                editor.left(true, shift || key == Key::Char('B'))
            }
            Key::Char('f' | 'F') if alt && !ctrl => {
                editor.right(true, shift || key == Key::Char('F'))
            }
            Key::Char('d') if alt && !ctrl => editor.delete(true),
            // Terminals without the kitty protocol send ctrl+backspace as ^H.
            Key::Char('h') if ctrl => editor.backspace(true),
            // A newline where shift+enter does not reach the app (^J).
            Key::Char('j') if ctrl => editor.insert("\n"),
            // Earlier prompts of this session, newest first.
            Key::Up if alt && !shift => self.recall(-1),
            Key::Down if alt && !shift => self.recall(1),
            // A leading slash opens the same menu ctrl+p does; the slash stays
            // in the box so an unknown name (a path) can still be typed and sent.
            Key::Char('/') if editor.is_empty() => {
                editor.insert("/");
                self.slash_typed();
            }
            // A control character (a terminal's leftovers) is never typed.
            Key::Char(character) if !ctrl && !character.is_control() => {
                editor.insert(character.encode_utf8(&mut [0; 4]))
            }
            Key::Enter if shift || alt => editor.insert("\n"),
            Key::Enter => self.send(),
            Key::Tab => editor.insert("    "),
            // An image token goes whole: one key takes the image out.
            Key::Backspace | Key::Delete if !ctrl && !alt && editor.selection().is_none() => {
                let at = editor.cursor();
                let token = shroom_harness::ai::image::tokens(editor.text())
                    .into_iter()
                    .find(|(range, _)| match key {
                        Key::Backspace => range.start < at && at <= range.end,
                        _ => range.start <= at && at < range.end,
                    });
                match token {
                    Some((range, _)) => {
                        editor.move_to(range.start, false);
                        editor.move_to(range.end, true);
                        editor.backspace(false);
                        self.notice = Some("✓ image removed · ctrl+z brings it back".into());
                    }
                    None if key == Key::Backspace => editor.backspace(false),
                    None => editor.delete(false),
                }
            }
            Key::Backspace => editor.backspace(ctrl || alt),
            Key::Delete => editor.delete(ctrl || alt),
            Key::Left => editor.left(ctrl || alt, shift),
            Key::Right => editor.right(ctrl || alt, shift),
            Key::Home if ctrl && editor.is_empty() => self.scroll = self.max_scroll,
            Key::End if ctrl && editor.is_empty() => self.scroll = 0,
            Key::Home if ctrl => editor.doc_start(shift),
            Key::End if ctrl => editor.doc_end(shift),
            Key::Home => editor.home(shift),
            Key::End => editor.end(shift),
            Key::Up => {
                if !editor.up(shift) {
                    if shift {
                        editor.doc_start(true);
                    } else {
                        self.scroll_by(1);
                    }
                }
            }
            Key::Down => {
                if !editor.down(shift) {
                    if shift {
                        editor.doc_end(true);
                    } else {
                        self.scroll_by(-1);
                    }
                }
            }
            Key::PageUp => self.scroll_by(page),
            Key::PageDown => self.scroll_by(-page),
            // Esc cancels: it stops the answer running, and it never takes
            // the text in the box with it.
            Key::Esc if self.cancel.is_some() => {
                self.last_esc = None;
                self.stop();
            }
            // Twice on an empty box: rewind (as in Claude Code).
            Key::Esc if editor.is_empty() => {
                let now = std::time::Instant::now();
                let twice = self.last_esc.is_some_and(|then| {
                    now.duration_since(then) < std::time::Duration::from_millis(600)
                });
                self.last_esc = if twice { None } else { Some(now) };
                if twice {
                    self.open_rewind();
                }
            }
            // Nothing to cancel: it only lets go of a selection.
            Key::Esc => {
                self.last_esc = None;
                editor.deselect();
            }
            _ => {}
        }
        Outcome::Redraw
    }

    /// alt+↑ / alt+↓: step through this session's prompts (`by` < 0 older),
    /// the text being written kept to come back to past the newest.
    fn recall(&mut self, by: isize) {
        let prompts = crate::prompts(&self.client.view().transcript);
        if prompts.is_empty() {
            self.notice = Some("no earlier prompts in this session".into());
            return;
        }
        let next = match self.recalled.take() {
            None if by > 0 => return,
            None => {
                self.draft = self.editor.text().to_string();
                Some(prompts.len() - 1)
            }
            Some((at, _)) => (at as isize + by)
                .try_into()
                .ok()
                .filter(|&at: &usize| at < prompts.len())
                .or((by < 0).then_some(0)),
        };
        let text = match next {
            Some(at) => {
                self.recalled = Some((at, prompts.len()));
                prompts[at].clone()
            }
            None => std::mem::take(&mut self.draft),
        };
        self.editor = Editor::default();
        self.editor.insert(&text);
    }

    fn send(&mut self) {
        let prompt = self.editor.text().trim().to_string();
        // `/name` runs a command; an unknown name is ordinary text, so a path
        // or a pasted line still reaches the model unchanged.
        if self.run_slash(&prompt) {
            self.editor = Editor::default();
            return;
        }
        let viewed = self.client.app().selected().map(|doc| doc.id);
        // Enter on an empty box after a failure or a stop: carry on.
        // Also after a restart: the last answer in the chat is a failure note.
        let ended_badly = self
            .client
            .view()
            .transcript
            .iter()
            .rev()
            .find(|line| !line.trim().is_empty())
            .is_some_and(|line| line.starts_with(crate::FAIL) || line.trim() == "*(stopped)*");
        if self.pending_images > 0 {
            self.notice = Some("an image is still being prepared · a moment".into());
            return;
        }
        // Pasted images go where their tokens are; `@path` to an image
        // attaches it after the text, and the words stay in the prompt.
        let (prompt, mut images) = self.placed_prompt(&prompt);
        for path in mentioned_images(&prompt, &self.cwd()) {
            match shroom_harness::ai::image::prepare_file(&path, &self.image_store()) {
                Ok(image) => images.push(image),
                Err(why) => {
                    self.notice = Some(format!("can't attach {}: {why}", path.display()));
                    return;
                }
            }
        }
        let resume = prompt.is_empty()
            && images.is_empty()
            && ((self.failed.is_some() && self.failed == viewed) || ended_badly);
        if prompt.is_empty() && images.is_empty() && !resume {
            return;
        }
        // One run at a time. Typed into the session that is answering, the
        // message steers it: the agent reads it after its current step.
        if self.clock.generating() {
            // ponytail: images can't steer a running answer; they wait in the box.
            match &self.steer {
                _ if !images.is_empty() => {
                    self.notice = Some("images wait for this answer to end · esc stops it".into())
                }
                Some(inbox) if self.live_doc == viewed && !prompt.is_empty() => {
                    if let Ok(mut queue) = inbox.lock() {
                        queue.push(prompt);
                    }
                    self.editor = Editor::default();
                    self.notice = Some("✓ queued · the agent reads it after this step".into());
                }
                _ => self.notice = Some("still answering · esc stops it".into()),
            }
            return;
        }
        let Some(doc) = self.client.app().selected().map(|doc| doc.id) else {
            return;
        };
        self.attached.clear();
        self.start(doc, prompt, images, resume);
    }

    /// Start a run of `doc` (the session shown, or one being woken by a
    /// job note in the background) with `prompt` as the user's message.
    fn start(
        &mut self,
        doc: DocId,
        prompt: String,
        images: Vec<shroom_harness::ai::Image>,
        resume: bool,
    ) {
        // The exact conversation (tool calls and results included) keeps the
        // provider's prompt cache warm across restarts; the transcript text
        // is the fallback for sessions from before conversations were saved.
        let mut messages = match self.conversations.get(&doc) {
            Some(messages) => messages.clone(),
            None => self
                .load_conversation(doc)
                .unwrap_or_else(|| history(&self.client.view().transcript)),
        };
        // A summary written while this session was idle, if nothing moved.
        self.take_precompacted(doc, &mut messages);
        let prompt = if resume {
            "continue".to_string()
        } else {
            prompt
        };
        let mut turn = format!(
            "{}{}",
            crate::clock_line(std::time::SystemTime::now()),
            crate::user_turn(&prompt)
        );
        for image in &images {
            turn.push_str(&image_line(image));
        }
        let body = self.body_len(doc);
        let mark = git::Mark::new(if resume { "" } else { &prompt }, body, messages.len());
        messages.push(shroom_harness::ai::image::inline_message(&prompt, images));
        self.append_to(doc, &turn);
        // An unnamed session takes its first prompt as its name.
        if let Some(doc) = self.client.app().selected()
            && is_default_title(&doc.title)
            && let Some(name) = first_prompt(&doc.body)
        {
            self.dispatch(Action::Rename(name));
        }
        self.failed = None;
        if self.launch(doc, messages, mark) {
            self.editor = Editor::default();
            self.scroll = 0;
        }
    }

    fn body_len(&self, doc: DocId) -> usize {
        self.client
            .app()
            .docs()
            .iter()
            .find(|d| d.id == doc)
            .map_or(0, |d| d.body.len())
    }

    /// Hand `messages` to the worker as a run of `doc`; false if it is gone.
    fn launch(&mut self, doc: DocId, mut messages: Vec<Message>, mark: git::Mark) -> bool {
        let model = match self.entry().and_then(|entry| entry.model()) {
            Some(model) => model,
            None => fallback_model(&self.settings.model),
        };
        self.save_session_model(doc);
        let session = self.session_key(doc);
        // What the plugins want the model to keep in mind, with this turn's
        // message (never the system prompt: its cache stays warm). If the
        // plugins are busy (a state save), go ahead without reminders rather
        // than make the user's message wait on the UI thread.
        let reminders = match self.ext.try_lock() {
            Some(mut ext) => ext.remind(&plugin_ctx(&session, serde_json::Map::new())),
            None => Vec::new(),
        };
        if !reminders.is_empty() {
            let text = reminders.join("\n\n");
            match messages.last_mut() {
                Some(last) if last.role == shroom_harness::ai::Role::User => {
                    last.content.push(shroom_harness::ai::Content::Text {
                        text: format!("\n\n{text}"),
                    });
                }
                _ => messages.push(Message::user(text)),
            }
        }
        // Fresh when the plugins are free, else their last snapshot: never
        // a wait on the UI thread.
        let functions = self.ext.functions();
        let plugins = (!functions.is_empty()).then(|| {
            let names = functions
                .iter()
                .flat_map(|functions| functions.names.iter().map(|name| intern(name)))
                .collect();
            let docs = functions
                .iter()
                .map(|functions| functions.docs.trim())
                .collect::<Vec<_>>()
                .join("\n\n");
            let tools = PluginTools {
                ext: self.ext.clone(),
                names,
                session,
            };
            (Arc::new(tools) as Arc<dyn shroom_harness::js::Host>, docs)
        });
        self.show_context(doc, &messages);
        let cancel = CancellationToken::new();
        let inbox = Inbox::default();
        let scope = self.agent_scope(doc);
        self.scope_docs.insert(scope.clone(), doc);
        let job = Job {
            doc,
            scope,
            messages,
            model: model.clone(),
            effort: self.effort(),
            cancel: cancel.clone(),
            key: self.settings.model.clone(),
            window: self.entry().map_or(0, |entry| entry.context),
            summarizers: self.summarizers(model),
            inbox: inbox.clone(),
            catalog: self.catalog.clone(),
            checkpoint: (self.checkpoints(doc), mark),
            agy_home: self.agy_home(doc),
            plugins,
        };
        if self.worker.jobs.send(job).is_err() {
            self.notice = Some("agent thread stopped · restart the app".into());
            return false;
        }
        self.cancel = Some(cancel);
        self.steer = Some(inbox);
        self.live_doc = Some(doc);
        self.live.clear();
        self.live_version = self.live_version.wrapping_add(1);
        self.usage = Usage::default();
        self.call_usage = Usage::default();
        self.clock.start();
        self.mesh_meta(doc);
        true
    }

    /// `doc`'s background jobs, if it ever had any.
    fn jobs(&self, doc: DocId) -> Option<Arc<shroom_harness::js::Jobs>> {
        self.worker.doc_jobs.lock().ok()?.get(&doc).cloned()
    }

    /// A job of `doc` has news for the model. A run of `doc` reads it
    /// after its current step; an idle `doc` gets a turn for it (like
    /// a message from the user, shown as a note); with another session
    /// answering it waits for that run to end.
    fn job_note(&mut self, doc: DocId) {
        if self.clock.generating() {
            return;
        }
        let Some(jobs) = self.jobs(doc) else {
            return;
        };
        let notes = jobs.pending();
        if notes.is_empty() {
            return;
        }
        // Only sessions that ran have jobs, so the exact conversation exists.
        let Some(mut messages) = self
            .conversations
            .get(&doc)
            .cloned()
            .or_else(|| self.load_conversation(doc))
        else {
            return;
        };
        let text = notes.join(
            "

",
        );
        match messages.last_mut() {
            Some(last) if last.role == shroom_harness::ai::Role::User => {
                last.content.push(shroom_harness::ai::Content::Text {
                    text: format!(
                        "

{text}"
                    ),
                });
            }
            _ => messages.push(Message::user(text)),
        }
        let mark = git::Mark::new("", self.body_len(doc), messages.len());
        self.failed = None;
        if self.launch(doc, messages, mark) {
            self.live = notes.iter().map(|note| job_segment(note)).collect();
            self.live_version = self.live_version.wrapping_add(1);
        }
    }

    /// After a run: a session whose jobs have news while it ran (or while
    /// another session did) gets its turn now.
    fn wake_jobs(&mut self) {
        let waiting: Vec<DocId> = self
            .worker
            .doc_jobs
            .lock()
            .map(|jobs| {
                jobs.iter()
                    .filter(|(_, jobs)| jobs.has_pending())
                    .map(|(doc, _)| *doc)
                    .collect()
            })
            .unwrap_or_default();
        for doc in waiting {
            if self.clock.generating() {
                return;
            }
            self.job_note(doc);
        }
        while !self.clock.generating() {
            let Some((doc, prompt, model, effort)) = self.pending_remote_prompts.pop_front() else {
                break;
            };
            self.run_remote_prompt(doc, prompt, model, effort);
        }
    }

    /// Lay out one screen of `cols` × `rows` cells.
    pub fn frame(&mut self, cols: usize, rows: usize) -> Frame {
        self.frame_at(cols, rows, std::time::Instant::now())
    }

    /// [`Chat::frame`] at a given time (tests drive the clock).
    pub fn frame_at(&mut self, window: usize, rows: usize, now: std::time::Instant) -> Frame {
        let frame_t0 = std::time::Instant::now();
        let mut seg_parse = std::time::Duration::ZERO;
        let mut seg_splice = std::time::Duration::ZERO;
        let mut splice_span = 0usize;
        let mut spliced_ok = false;
        let mut seg_full = std::time::Duration::ZERO;
        self.motions.tick(now);
        if self
            .pin
            .as_ref()
            .is_some_and(|pin| pin.scroll.is_some_and(|at| at != self.scroll))
        {
            // The reader scrolled: the view is theirs again.
            self.pin = None;
        }
        for (id, on) in &self.hover_targets {
            self.motions
                .ease(Anim::Hover(*id), f64::from(u8::from(*on)), Ease::HOVER_FADE);
        }
        self.hover_targets.retain(|_, on| *on);
        self.controls.frame(&mut self.motions);
        // Everything below lays out one column of `cols` cells; it is then
        // centered in the window.
        let window = window.max(10);
        let cols = window.min(self.column);
        self.window_cols = window;
        let margin = (window - cols) / 2;
        self.margin = margin;
        let view = self.client.view();
        let copy = self.mouse.then_some("copy");
        // The last column is the scrollbar; one blank column keeps it off
        // the text (code panels and the prompt band reach the edge).
        let width = cols - 2;
        let viewed_doc = self.client.app().selected().map_or(0, |doc| doc.id);
        // Another session's layout is parked, this one's adopted: coming
        // back to a session lays out nothing if it was framed before.
        if self
            .cache
            .as_ref()
            .is_some_and(|cache| cache.doc != viewed_doc)
        {
            let parked = self.cache.take().expect("checked above");
            if self.stash.len() >= 8
                && let Some(evict) = self.stash.keys().next().copied()
            {
                self.stash.remove(&evict);
            }
            self.stash.insert(parked.doc, parked);
        }
        if self.cache.is_none() {
            self.cache = self.stash.remove(&viewed_doc);
        }
        let fresh_why = match self.cache.as_ref() {
            Some(cache) if cache.version == self.version && cache.width == width => "fresh",
            Some(cache) if cache.version != self.version => "version",
            Some(_) => "width",
            None => "nocache",
        };
        let fresh = fresh_why == "fresh";
        if !fresh {
            let fold = layout::Fold {
                all: self.settings.details,
                open: self.unfolded.get(&viewed_doc),
                outputs: self.outputs.get(&viewed_doc),
                base: 0,
            };
            let body = self
                .client
                .app()
                .selected()
                .map_or("", |doc| doc.body.as_str());
            let legacy = !view
                .transcript
                .iter()
                .any(|line| line.starts_with(crate::USER));
            let parse_t = std::time::Instant::now();
            let (mark_now, mark_prefix) =
                body_marks(body, self.cache.as_ref().map_or(0, |cache| cache.body_len));
            // Parse only what grew: the cached parse resumes at the
            // last whole line when the body's head is unchanged.
            let intact = self.cache.as_ref().is_some_and(|cache| {
                cache.doc == viewed_doc
                    && cache.legacy == legacy
                    && body.len() >= cache.body_len
                    && body.is_char_boundary(cache.body_len)
                    && mark_prefix == cache.head_mark
            });
            let complete = if body.is_empty() || body.ends_with('\n') {
                view.transcript.len()
            } else {
                view.transcript.len().saturating_sub(1)
            };
            let (parsed, parse_state, parsed_complete) =
                parsed_growth(&mut self.cache, &view.transcript, complete, intact, legacy);
            seg_parse = parse_t.elapsed();
            // A grown transcript (the common case: a turn landing, the
            // next prompt posted) only re-lays from its last prompt
            // group: splice the tail onto the cached layout instead of
            // re-laying every turn. Anything else -- a resize, a fold
            // change, a body that no longer starts with the cached one,
            // another session -- lays out whole.
            let spliced = self.cache.as_mut().and_then(|cache| {
                if cache.doc != viewed_doc
                    || cache.width != width
                    || cache.fold_version != self.fold_version
                    || cache.details != self.settings.details
                    || cache.legacy != legacy
                    || body.len() < cache.body_len
                    || !body.is_char_boundary(cache.body_len)
                    || mark_prefix != cache.head_mark
                {
                    return None;
                }
                // Last prompt group start in parsed lines. Anchor keys
                // are parsed indexes (the parser drops clock and
                // separator lines), so the splice point must be found
                // in the same space: in raw-line space the boundary
                // sits past every cached anchor of the previous turn,
                // and splicing at the last of them deletes its answer
                // when a new prompt is posted.
                let boundary = parsed
                    .iter()
                    .rposition(|line| line.role == crate::Role::User)?;
                let boundary = (0..=boundary)
                    .rev()
                    .find(|&at| at == 0 || parsed[at - 1].role != crate::Role::User)?;
                // Where the group's rows start in the cache: its own
                // anchor when it was already there (its answer
                // landing) -- never a later anchor of the cached part
                // of it, which the tail re-lays anyway. A group past
                // the cached lines is new (a prompt just posted):
                // splice at the very end, keeping the turn above it.
                let top = if boundary < cache.parsed_lines {
                    cache
                        .laid
                        .anchors
                        .iter()
                        .find(|(key, _)| *key == boundary)
                        .map(|(_, row)| *row)?
                } else {
                    cache.laid.rows.len()
                };
                splice_span = parsed.len() - boundary;
                let tail_fold = layout::Fold {
                    base: boundary,
                    ..fold
                };
                let splice_t = std::time::Instant::now();
                let tail = layout::tail_rows(&parsed[boundary..], width, copy, tail_fold);
                seg_splice = splice_t.elapsed();
                let drop = cache.laid.rows.len().saturating_sub(top);
                cache.laid.splice(top, drop, Vec::new());
                if boundary >= cache.parsed_lines && !cache.laid.rows.is_empty() {
                    // lines_rows puts one blank row before each block
                    // of a layout that already has rows; the tail laid
                    // on its own has none before its first block.
                    cache.laid.rows.push(Row::new());
                }
                cache.laid.extend(tail);
                let has_code = cache.has_code
                    || parsed[boundary..]
                        .iter()
                        .any(|line| line.text.trim_start().starts_with("```"));
                spliced_ok = true;
                Some((parsed.len(), has_code))
            });
            match spliced {
                Some((parsed_lines, has_code)) => {
                    let cache = self.cache.as_mut().expect("spliced in place");
                    cache.version = self.version;
                    cache.doc = viewed_doc;
                    cache.body_len = body.len();
                    cache.head_mark = mark_now;
                    cache.parsed_lines = parsed_lines;
                    cache.legacy = legacy;
                    cache.has_code = has_code;
                    cache.raw_done = complete;
                    cache.parsed = {
                        let mut done = parsed;
                        done.truncate(parsed_complete);
                        done
                    };
                    cache.clock_at = parse_state.0;
                    cache.prev_role = parse_state.1;
                    cache.pending_blank = parse_state.2;
                }
                None => {
                    let parsed_lines = parsed.len();
                    let mut parsed = parsed;
                    parsed.truncate(parsed_complete);
                    self.cache = Some(Cache {
                        version: self.version,
                        width,
                        laid: {
                            let full_t = std::time::Instant::now();
                            let laid = layout::transcript_rows_parsed(&parsed, width, copy, fold);
                            seg_full = full_t.elapsed();
                            laid
                        },
                        has_code: view
                            .transcript
                            .iter()
                            .any(|line| line.trim_start().starts_with("```")),
                        doc: viewed_doc,
                        body_len: body.len(),
                        head_mark: mark_now,
                        parsed_lines,
                        legacy,
                        fold_version: self.fold_version,
                        details: self.settings.details,
                        raw_done: complete,
                        parsed,
                        clock_at: parse_state.0,
                        prev_role: parse_state.1,
                        pending_blank: parse_state.2,
                    });
                }
            }
        }
        let post_t = std::time::Instant::now();
        // Out of self for the frame, so animation state can change meanwhile.
        let Some(mut cache) = self.cache.take() else {
            unreachable!("cache was just filled");
        };
        let full = self.folding_view(&mut cache.laid);
        // The welcome rows are this frame's only; the stored layout stays.
        let stored_rows = cache.laid.rows.len();

        // Prompt box: at most INPUT_ROWS, scrolled so the caret stays visible.
        let input_width = width.saturating_sub(self.input_room).max(12);
        let placeholder = if self.clock.generating() {
            STEER_PLACEHOLDER
        } else {
            PLACEHOLDER
        };
        let (input, caret) = layout::input(
            &self.editor,
            placeholder,
            input_width,
            self.mode == Mode::Chat,
        );
        // The box grows and shrinks a row at a time instead of jumping.
        let wanted = input.len().min(INPUT_ROWS);
        let height = self
            .motions
            .follow(Anim::Input, wanted as f64, Spring::GLIDE);
        let shown = (height.round() as usize)
            .clamp(1, wanted.max(1))
            .min(rows.saturating_sub(3).max(1));
        let max_top = input.len() - shown;
        self.input_top = self
            .input_top
            .clamp((caret + 1).saturating_sub(shown), caret)
            .min(max_top);
        let input_total = input.len();
        let mut input: Vec<_> = input.into_iter().skip(self.input_top).take(shown).collect();
        // Running subagents get a dock above the prompt with a fixed height
        // per agent (badge + newest call), so their progress never shifts
        // the transcript; its size only changes when one starts or ends.
        let viewed_doc = self.client.app().selected().map(|doc| doc.id);
        let dock = viewed_doc
            .map(|doc| self.dock(doc, width))
            .unwrap_or_default();
        let dock_target = dock.len().min(rows / 3);
        let dock_height = self
            .motions
            .follow(Anim::Dock, dock_target as f64, Spring::GLIDE);
        let mut dock_shown = (dock_height.round() as usize).min(dock.len());
        // Attached images wait as one row of chips above the prompt.
        let mut chips = self.chips(width);
        // Steering messages the agent has not read yet: a row each, above the
        // prompt, so what is queued is visible and can be dropped.
        let queued = self.queued();
        let mut queued_rows =
            queued.len().min(QUEUED_ROWS) + usize::from(queued.len() > QUEUED_ROWS);
        let mut progress = self.progress_rows(width);
        // The rule and the two bottom lines are fixed; everything else below
        // the transcript shares the rest of a short window. Drop the running
        // call's tail first, then dock rows, then queued rows, so the prompt
        // and the bottom lines always stay on screen.
        let budget = rows.saturating_sub(3 + shown);
        let mut extra = progress.len() + dock_shown + queued_rows + usize::from(chips.is_some());
        while extra > budget {
            if !progress.is_empty() {
                // Keep the newest lines of the running call's tail.
                progress.remove(0);
                extra -= 1;
            } else if dock_shown > 0 {
                dock_shown -= 1;
                extra -= 1;
            } else if queued_rows > 0 {
                queued_rows -= 1;
                extra -= 1;
            } else if chips.is_some() {
                chips = None;
                extra -= 1;
            } else {
                break;
            }
        }
        let queued_visible = if queued_rows == 0 {
            0
        } else if queued_rows >= queued.len() {
            queued.len()
        } else {
            queued_rows - 1
        };
        let queued_more = queued.len() > queued_visible;
        let queued_shown = queued_visible + usize::from(queued_more);
        // The terminal has no Material card to hold the composer together:
        // chips and prompt rows share the input bar's surface instead.
        if !self.pixels {
            if let Some(chips) = chips.as_mut() {
                input_bar(chips, cols);
            }
            for row in &mut input {
                input_bar(&mut row.row, cols);
            }
        }
        let viewport = rows.saturating_sub(
            3 + shown + dock_shown + usize::from(chips.is_some()) + queued_shown + progress.len(),
        );

        // An empty session: its welcome, as rows (the window draws its own
        // over them).
        let welcome = self.welcome();
        // Where its example tasks start, so a click can pick one.
        let mut starters_at = None;
        if let Some(welcome) = &welcome
            && cache.laid.rows.is_empty()
            && !self.pixels
        {
            cache.laid.rows = Self::welcome_rows(welcome, width);
            // They sit above the blank row and the f1 line that end it.
            starters_at = cache
                .laid
                .rows
                .len()
                .checked_sub(2 + welcome.starters.len())
                .map(|first| (first, welcome.starters.len()));
        }
        // The welcome giving way to the chat (or back) is a new picture.
        if welcome.is_some() != self.was_welcome {
            self.was_welcome = welcome.is_some();
            self.refade = self.seen.is_some();
        }
        // Live tail: the answer in flight (only in the session that asked),
        // then a spinner row with time, tokens and how to stop.
        let stored = cache.laid.rows.len();
        let mut tail = Laid::default();
        let viewed = self.client.app().selected().map(|doc| doc.id);
        let answering = self.clock.running_secs().is_some() && viewed == self.live_doc;
        let remote_viewing =
            !answering && viewed.is_some_and(|doc| self.remote_live.contains_key(&doc));
        if answering || remote_viewing {
            // The answer in flight folds what is done and shows what is
            // happening now; ctrl+o shows all of it. A prompt typed while it
            // worked is a prompt band, as it will be once stored.
            let fold = layout::Fold {
                all: self.settings.details,
                open: self.unfolded.get(&viewed.unwrap_or(0)),
                outputs: self.outputs.get(&viewed.unwrap_or(0)),
                // A turn in flight takes its keys after the stored lines, so a
                // click on one of its steps cannot open a stored step.
                base: view.transcript.len(),
            };
            // Keyed on the live version (bumped where live changes), the
            // stored line count (fold keys ride on it) and, while a call
            // runs, its elapsed second: no serialize-and-hash of the whole
            // run per frame. A remote tail has its own version and no local
            // ticking clock (its snapshots already carry the elapsed times).
            let key = if answering {
                let tick = if ticking(&self.live) {
                    self.clock.running_secs().map_or(0, |secs| secs as u64)
                } else {
                    0
                };
                (true, self.live_version, view.transcript.len(), tick)
            } else {
                (false, self.remote_live_version, view.transcript.len(), 0)
            };
            tail = if self.folding.is_none()
                && let Some((cached_key, cached_width, cached_fold, laid)) = &self.live_cache
                && *cached_key == key
                && *cached_width == width
                && *cached_fold == self.fold_version
            {
                laid.clone()
            } else {
                let text = if answering {
                    serialize(&self.live)
                } else {
                    viewed
                        .and_then(|doc| self.remote_live.get(&doc))
                        .map(|(text, _)| text.clone())
                        .unwrap_or_default()
                };
                let laid = layout::live_rows(&text, width, copy, fold);
                if self.folding.is_none() {
                    self.live_cache = Some((key, width, self.fold_version, laid.clone()));
                }
                laid
            };
            // Its steps fold and open like the stored ones, on the same
            // animation: only one layout holds the step, so only one shows it.
            self.fold_rows(&mut tail);
            if !tail.rows.is_empty() {
                tail.rows.push(Row::new());
            }
        }
        let mut spinner_in_tail = None;
        if let Some(elapsed) = self.clock.running_secs()
            && viewed == self.live_doc
        {
            let word = spinner_word(elapsed);
            // Waiting to retry: say why and how long, in warning colour.
            let waiting = self.retrying.as_ref().and_then(|(why, at)| {
                let left = at
                    .saturating_duration_since(std::time::Instant::now())
                    .as_secs_f64();
                (left > 0.0).then(|| format!("↻ {why} in {left:.0}s "))
            });
            match waiting {
                Some(waiting) => tail.rows.extend(waiting_rows(&waiting, elapsed, width)),
                None => {
                    // Long silence from the provider: say so, and which try
                    // this is, instead of looking hung.
                    let quiet = self.last_data.elapsed().as_secs();
                    let quiet = (quiet >= 15)
                        .then(|| format!("no data {quiet}s · try {}", self.attempt_no.max(1)));
                    spinner_in_tail = Some(tail.rows.len());
                    tail.rows.extend(working_rows(
                        word,
                        elapsed,
                        self.usage.output,
                        cached_share(&self.call_usage),
                        quiet.as_deref(),
                        width,
                    ));
                }
            }
        }
        let gap = usize::from(stored > 0 && !tail.rows.is_empty());
        let spinner = spinner_in_tail.map(|at| stored + gap + at);
        // The window (as zeron): the newest prompt sits at the top of the
        // view with room below for its answer, which fills that room as it
        // streams. Blank rows after the content make the room; they shrink
        // as the answer grows, so nothing on screen moves.
        let last_prompt = cache
            .laid
            .panels
            .iter()
            .filter(|(_, _, kind)| *kind == layout::Panel::Prompt)
            .map(|(rows, ..)| rows.start)
            .max();
        let content_rows = stored + gap + tail.rows.len();
        let room = match last_prompt {
            Some(top) if self.pixels => {
                // One row of air above the bubble.
                viewport.saturating_sub(content_rows - top.saturating_sub(1))
            }
            _ => 0,
        };
        let total = content_rows + room;
        self.tail_rows = tail.rows.clone();
        self.viewport = viewport;
        self.max_scroll = total.saturating_sub(viewport);
        // Folding: the pinned part stays on its row, so nothing jumps.
        if let Some(pin) = self.pin.as_mut() {
            let at = cache
                .laid
                .anchors
                .iter()
                .find(|(key, _)| *key == pin.key)
                .map(|(_, row)| *row)
                .or_else(|| {
                    tail.anchors
                        .iter()
                        .find(|(key, _)| *key == pin.key)
                        .map(|(_, row)| stored + gap + row)
                });
            match at {
                Some(index) if pin.doc == viewed => {
                    let end = (index + viewport).saturating_sub(pin.row).min(total);
                    self.scroll = (total - end).min(self.max_scroll);
                    pin.scroll = Some(self.scroll);
                    self.motions.snap(Anim::Scroll, self.scroll as f64);
                    // Rows came or went, but nothing arrived: no fade, no
                    // keeping the place some other way.
                    if let Some(seen) = self.seen.as_mut()
                        && seen.doc == viewed
                        && seen.width == width
                    {
                        seen.total = total;
                    }
                }
                _ => self.pin = None,
            }
            if self.folding.is_none() {
                self.pin = None;
            }
        }
        self.scroll = self.scroll.min(self.max_scroll);
        // Shown scroll glides to `self.scroll`; grid clients round it to rows.
        let offset = self.animate_transcript(viewed, width, total);
        let whole = if self.pixels {
            offset.floor()
        } else {
            offset.round()
        } as usize;
        let shift = if self.pixels {
            (offset - offset.floor()) as f32
        } else {
            0.0
        };
        // History grows upward from the input: pad the top, never the bottom.
        let end = total - whole.min(total);
        let start = end.saturating_sub(viewport);
        let pad = viewport - (end - start);
        let blank = Row::new();
        // Only the window's rows are ever read below, so rows are
        // addressed by segment (stored, gap, live tail, room) instead of
        // collecting a reference to every stored row each frame.
        let row_at = |index: usize| -> &Row {
            if index < stored {
                &cache.laid.rows[index]
            } else if index < stored + gap {
                &blank
            } else if index < stored + gap + tail.rows.len() {
                &tail.rows[index - stored - gap]
            } else {
                &blank
            }
        };
        let whole_fade = self.motions.value(&Anim::Content).unwrap_or(1.0);
        let faded = |index: usize| {
            let mut row = row_at(index).clone();
            let t = self.motions.value(&Anim::Row(index)).unwrap_or(1.0) * whole_fade;
            if self.pixels && t < 1.0 {
                // The window draws panel fill as cards (which fade on their
                // own); faded, the fill would no longer read as panel and
                // show as bands over the text.
                for run in row.iter_mut() {
                    if run.paint.bg == Some(NIGHT.surface) {
                        run.paint.bg = None;
                    }
                }
            }
            motion::fade(&mut row, NIGHT.bg, t);
            row
        };
        self.shown_from = (start, pad);
        let picked = self.picked_span();
        let mark = |index: usize, row: Row| match picked {
            Some(((r0, c0), (r1, c1))) if (r0..=r1).contains(&index) => {
                let from = if index == r0 { c0 } else { 0 };
                let to = if index == r1 { c1 } else { usize::MAX / 2 };
                layout::highlight(&row, from..to, NIGHT.select)
            }
            _ => row,
        };
        let mut screen: Vec<Row> = vec![Row::new(); pad];
        screen.extend((start..end).map(|index| mark(index, faded(index))));
        let busy = spinner
            .filter(|index| (start..end).contains(index))
            .map(|index| pad + index - start);
        let above = (shift > 0.0 && start > 0).then(|| faded(start - 1));
        // Cards of stored rows (prompts, code), in transcript screen rows.
        let tail_panels = tail.panels.iter().map(|(rows, cols, kind)| {
            (
                rows.start + stored + gap..rows.end + stored + gap,
                cols.clone(),
                *kind,
            )
        });
        let cards: Vec<Card> = row_window(&cache.laid.panels, start, end, true, |(rows, ..)| {
            rows.start
        })
        .iter()
        .cloned()
        .chain(tail_panels)
        .filter(|(rows, ..)| rows.end > start && rows.start < end)
        .map(|(rows, cols, kind)| Card {
            top: pad as isize + rows.start as isize - start as isize,
            rows: rows.len(),
            cols,
            kind,
            fade: (self.motions.value(&Anim::Row(rows.start)).unwrap_or(1.0) * whole_fade) as f32,
        })
        .collect();

        self.cols = cols;
        self.total = total;
        // Content is laid out one column narrow; the bars take that column.
        let bars: Vec<layout::Bar> = [
            layout::bar(cols - 1, 0, viewport, total, start)
                .map(|bar| bar.with(layout::TRANSCRIPT_BAR)),
            layout::bar(cols - 1, viewport + 1, shown, input_total, self.input_top)
                .map(|bar| bar.with(layout::PROMPT_BAR)),
        ]
        .into_iter()
        .flatten()
        .map(|bar| self.open_bar(bar))
        .collect();
        // A bar that is gone can't be hovered (no leave event will come).
        for id in [layout::TRANSCRIPT_BAR, layout::PROMPT_BAR] {
            if !bars.iter().any(|bar| bar.id == id) {
                self.bars_hovered[id] = false;
            }
        }

        // Pictures within view, in screen rows (stored rows, then the tail).
        let live_pictures = tail.images.iter().cloned().map(|mut picture| {
            picture.row += stored + gap;
            picture
        });
        let pictures: Vec<Shown> =
            row_window(&cache.laid.images, start, end, true, |picture| picture.row)
                .iter()
                .cloned()
                .chain(live_pictures)
                .filter(|picture| picture.row + picture.rows > start && picture.row < end)
                .map(|picture| {
                    let skip = start.saturating_sub(picture.row);
                    let visible = (picture.row + picture.rows).min(end) - picture.row.max(start);
                    let fade =
                        self.motions.value(&Anim::Row(picture.row)).unwrap_or(1.0) * whole_fade;
                    let mut picture = picture;
                    picture.row = pad + picture.row.max(start) - start;
                    Shown {
                        picture,
                        skip,
                        visible,
                        fade: fade as f32,
                    }
                })
                .collect();

        // Click targets, by screen row.
        let mut hits: Vec<Option<Hit>> = vec![None; screen.len()];
        if self.mouse {
            for shown in &pictures {
                for row in shown.picture.row..shown.picture.row + shown.visible {
                    if let Some(hit) = hits.get_mut(row) {
                        *hit = Some(Hit::Open(shown.picture.path.clone()));
                    }
                }
            }
            let live = tail.copies.into_iter().map(|mut copy| {
                copy.row += stored + gap;
                copy
            });
            let spots = row_window(&cache.laid.copies, start, end, false, |copy| copy.row)
                .iter()
                .filter_map(|copy| {
                    let panels = &cache.laid.panels;
                    let at = panels.partition_point(|(rows, ..)| rows.start < copy.row);
                    let panel = panels.get(at).filter(|(rows, _, kind)| {
                        *kind == layout::Panel::Code && rows.start == copy.row
                    })?;
                    ((start..end).contains(&copy.row)).then(|| {
                        (
                            pad + panel.0.start - start..pad + panel.0.end - start,
                            pad + copy.row - start,
                        )
                    })
                });
            // A step's body lights its ▾ header, which sits above the body.
            let steps = row_window(&cache.laid.spans, start, end, false, |(rows, _)| rows.start)
                .iter()
                .filter_map(|(rows, head)| {
                    let from = rows.start.max(start);
                    let to = rows.end.min(end);
                    ((start..end).contains(head) && from < to)
                        .then(|| (pad + from - start..pad + to - start, pad + head - start))
                });
            let live_steps = tail.spans.iter().filter_map(|(rows, head)| {
                let head = head + stored + gap;
                let from = (rows.start + stored + gap).max(start);
                let to = (rows.end + stored + gap).min(end);
                ((start..end).contains(&head) && from < to)
                    .then(|| (pad + from - start..pad + to - start, pad + head - start))
            });
            self.lights = spots.chain(steps).chain(live_steps).collect();
            let stored_copies = row_window(&cache.laid.copies, start, end, false, |copy| copy.row)
                .iter()
                .cloned();
            for copy in stored_copies.chain(live) {
                let row = copy.row;
                if (start..end).contains(&row) {
                    hits[pad + row - start] = Some(Hit::Copy(copy));
                }
            }
            if let Some((first, count)) = starters_at {
                for index in 0..count {
                    let row = first + index;
                    if (start..end).contains(&row) {
                        hits[pad + row - start] = Some(Hit::Starter(index));
                    }
                }
            }
            // Folded rows of stored turns open on click (the turn in flight
            // keeps changing, so its folds are not targets).
            for &(row, key) in row_window(&cache.laid.folds, start, end, false, |(row, _)| *row) {
                if (start..end).contains(&row) {
                    hits[pad + row - start] = Some(Hit::Unfold(key));
                }
            }
            // The turn in flight folds under the pointer too: what is done in
            // it does not change while it streams.
            for &(row, key) in &tail.folds {
                let row = stored + gap + row;
                if (start..end).contains(&row) {
                    hits[pad + row - start] = Some(Hit::Unfold(key));
                }
            }
            // A call's row and its output's first row open its whole output.
            let calls = row_window(&cache.laid.outputs, start, end, false, |(row, _)| *row)
                .iter()
                .copied()
                .chain(
                    tail.outputs
                        .iter()
                        .map(|&(row, key)| (stored + gap + row, key)),
                );
            for (row, key) in calls {
                if (start..end).contains(&row) {
                    hits[pad + row - start] = Some(Hit::Output(key));
                }
            }
            // The pointer's target: a folded run lifts its mark into the
            // accent, a code panel lights its copy button. A row that no
            // longer does anything (it moved under the pointer) lets go.
            match self.hovered.and_then(|row| hits.get(row)?.clone()) {
                Some(Hit::Unfold(_)) => {
                    if let Some(row) = self.hovered.and_then(|row| screen.get_mut(row)) {
                        layout::hover_row(row);
                    }
                }
                // The call and its output light together: they are one target.
                Some(Hit::Output(key)) => {
                    for at in [self.hovered, self.hovered.map(|row| row + 1)]
                        .into_iter()
                        .flatten()
                        .chain(self.hovered.and_then(|row| row.checked_sub(1)))
                    {
                        if matches!(hits.get(at), Some(Some(Hit::Output(k))) if *k == key)
                            && let Some(row) = screen.get_mut(at)
                        {
                            layout::hover_call(row);
                        }
                    }
                }
                Some(Hit::Copy(copy)) => {
                    if let Some(row) = self.hovered.and_then(|row| screen.get_mut(row)) {
                        layout::hover_copy(row, copy.cols.clone());
                    }
                }
                Some(Hit::Unqueue(_) | Hit::Job(_) | Hit::Panel(_) | Hit::Starter(_)) => {
                    if let Some(row) = self.hovered.and_then(|row| screen.get_mut(row)) {
                        layout::hover_row(row);
                    }
                }
                Some(_) => self.hovered = None,
                None => {}
            }
        }

        // The running call's tail, pinned above the dock.
        for row in progress {
            hits.push(None);
            screen.push(row);
        }
        // The dock unfolds from its top as it grows (oldest agent first).
        let dock_at = screen.len();
        // A job's row carries the × that stops it at its end, shown while the
        // pointer is on the row (red: on the ×).
        for (index, (mut row, link)) in dock.into_iter().take(dock_shown).enumerate() {
            let pointer = self.hovered == Some(dock_at + index);
            match link {
                DockLink::Job(id) => {
                    layout::cross(&mut row, cols, pointer, pointer && self.crossed());
                    hits.push(Some(Hit::Job(id)));
                }
                DockLink::Panel(name) => hits.push(Some(Hit::Panel(name))),
                DockLink::None => hits.push(None),
            }
            screen.push(row);
        }
        let dock_range = dock_at..screen.len();
        let rule = screen.len();
        screen.push(vec![run("─".repeat(cols), Paint::fg(NIGHT.faint))]);
        hits.push(None);
        for text in queued.iter().take(queued_visible) {
            let row = screen.len();
            let hovered = self.hovered == Some(row);
            screen.push(self.queued_row(text, cols, hovered, hovered && self.crossed()));
            hits.push(Some(Hit::Unqueue(text.clone())));
        }
        if queued_more {
            let more = queued.len() - queued_visible;
            screen.push(vec![run(
                clip_text(&format!("  … {more} more queued"), cols),
                Paint::fg(NIGHT.muted),
            )]);
            hits.push(None);
        }
        let chips_at = chips.is_some().then_some(screen.len());
        if let Some(chips) = chips {
            screen.push(chips);
            hits.push(None);
        }
        let composer_at = screen.len();
        self.input_map.clear();
        for (index, row) in input.into_iter().enumerate() {
            self.input_map.push(InputSpot {
                screen_row: screen.len(),
                start: row.start,
                end: row.end,
                cols: row.cols,
            });
            hits.push(Some(Hit::Input(index)));
            screen.push(row.row);
        }
        let composer = composer_at..screen.len();
        let (info, info_zones, status, zones) = self.bottom(cols, &view);
        cache.laid.rows.truncate(stored_rows);
        // Each visible message's clock, in screen rows: drawn into the free
        // space left of the column once the frame is centered.
        let clocks: Vec<(usize, String)> =
            row_window(&cache.laid.times, start, end, false, |(row, _)| *row)
                .iter()
                .filter(|(row, _)| (start..end).contains(row))
                .filter_map(|(row, at)| crate::clock_text(at).map(|text| (pad + row - start, text)))
                .collect();
        // The row peeking in above (pixels, mid-scroll) keeps its own.
        let above_clock = (start > 0)
            .then(|| {
                let times = &cache.laid.times;
                let at = times.partition_point(|(row, _)| *row < start - 1);
                times
                    .get(at)
                    .filter(|(row, _)| *row == start - 1)
                    .and_then(|(_, at)| crate::clock_text(at))
            })
            .flatten();
        if let Some(full) = full {
            cache.laid = full;
        }
        self.cache = Some(cache);
        // The bottom controls under the pointer light up.
        let mut info = info;
        if self.mouse
            && self.pointer == Some(screen.len())
            && let Some((range, ..)) = info_zones
                .iter()
                .find(|(range, ..)| range.contains(&self.pointer_col))
        {
            layout::paint_cols(
                &mut info,
                range.clone(),
                Paint {
                    underline: true,
                    hover: true,
                    ..TEXT
                },
            );
        }
        hits.push(self.mouse.then_some(Hit::Zones(info_zones)));
        let info_at = screen.len();
        screen.push(info);
        let mut status = status;
        if self.mouse
            && self.pointer == Some(screen.len())
            && let Some((range, ..)) = zones
                .iter()
                .find(|(range, ..)| range.contains(&self.pointer_col))
        {
            layout::paint_cols(
                &mut status,
                range.clone(),
                Paint {
                    underline: true,
                    hover: true,
                    ..TEXT
                },
            );
        }
        hits.push(self.mouse.then_some(Hit::Zones(zones)));
        let status_at = screen.len();
        screen.push(status);
        let chrome = self.pixels.then(|| self.chrome(&view));
        // How wide each screen row's content really is: a span hit ends
        // there, not at the column's edge.
        let widths: Vec<usize> = screen
            .iter()
            .map(|row| layout::trimmed_width(row))
            .collect();
        let cursors = hits
            .iter()
            .zip(&widths)
            .map(|(hit, width)| match hit {
                None => Vec::new(),
                Some(Hit::Input(_)) => vec![(0..cols, Cursor::Text)],
                Some(
                    Hit::Copy(_)
                    | Hit::Unfold(_)
                    | Hit::Output(_)
                    | Hit::Panel(_)
                    | Hit::Starter(_),
                ) => {
                    vec![(0..*width, Cursor::Pointer)]
                }
                Some(Hit::Open(_) | Hit::Unqueue(_) | Hit::Job(_)) => {
                    vec![(0..cols, Cursor::Pointer)]
                }
                Some(Hit::Zones(zones)) => zones
                    .iter()
                    .map(|(range, ..)| (range.clone(), Cursor::Pointer))
                    .collect(),
            })
            .enumerate()
            .map(|(row, mut zones)| {
                if zones.is_empty() && self.max_scroll > 0 && row < viewport {
                    zones.push((cols - 1..cols, Cursor::Pointer));
                }
                zones
            })
            .collect();
        self.hits = hits;
        self.hit_widths = widths;
        let popup = self.animate_popup(cols);
        let widget = self.usage_card();
        // A slow frame names its phases in timing.log (temporary diagnostic).
        let frame_total = frame_t0.elapsed();
        if frame_total > std::time::Duration::from_millis(6) {
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis());
            frame_timing(
                self,
                format!(
                    "frame2 {ts} pid={} doc={} why={fresh_why} ver={} width={width} parse={:.2} splice={:.2} span={splice_span} ok={spliced_ok} full={:.2} post={:.2} total={:.2}",
                    std::process::id(),
                    viewed_doc.unwrap_or(0),
                    self.version,
                    seg_parse.as_secs_f64() * 1000.0,
                    seg_splice.as_secs_f64() * 1000.0,
                    seg_full.as_secs_f64() * 1000.0,
                    post_t.elapsed().as_secs_f64() * 1000.0,
                    frame_total.as_secs_f64() * 1000.0
                ),
            );
        }
        let mut frame = Frame {
            cards,
            welcome,
            chrome,
            dock: dock_range,
            rule,
            chips: chips_at,
            composer,
            info: info_at,
            status: status_at,
            content: whole_fade as f32,
            column: 0..cols,
            rows: screen,
            viewport,
            shift,
            above,
            cursors,
            bars,
            popup,
            busy,
            widget,
            pictures,
        };
        center(&mut frame, margin);
        for (row, text) in &clocks {
            if let Some(line) = frame
                .rows
                .get(*row)
                .and_then(|line| with_clock(line, margin, text, whole_fade as f32))
            {
                frame.rows[*row] = line;
            }
        }
        if let Some(line) = frame
            .above
            .as_deref()
            .zip(above_clock)
            .and_then(|(row, at)| with_clock(row, margin, &at, whole_fade as f32))
        {
            frame.above = Some(line);
        }
        frame
    }

    /// What the window draws around the transcript: header, sidebar, keys.
    fn chrome(&mut self, view: &shroom_core::View) -> Chrome {
        let cwd = self.cwd();
        let current = self.client.app().selected().map(|doc| doc.id);
        let now = std::time::SystemTime::now();
        let infos = self.sessions();
        let sessions = infos
            .iter()
            .map(|session| {
                let running = self.agents.get(&session.id).map_or(0, |list| {
                    list.iter()
                        .filter(|info| info.status == Status::Running)
                        .count()
                });
                let state = if self.live_doc == Some(session.id) {
                    "answering".to_string()
                } else if running > 0 {
                    format!("{running} agent{}", if running == 1 { "" } else { "s" })
                } else if self.failed == Some(session.id) {
                    "stopped".to_string()
                } else {
                    String::new()
                };
                let turns = match session.turns {
                    0 => "empty".to_string(),
                    1 => "1 turn".to_string(),
                    n => format!("{n} turns"),
                };
                let when = session.used.map_or_else(String::new, |used| ago(used, now));
                SessionItem {
                    id: session.id,
                    title: if is_default_title(&session.title) {
                        "New session".to_string()
                    } else {
                        session.title.clone()
                    },
                    detail: if when.is_empty() {
                        turns
                    } else {
                        format!("{turns} · {when}")
                    },
                    state,
                    current: current == Some(session.id),
                }
            })
            .collect();
        let title = view
            .rows
            .iter()
            .find(|row| row.selected)
            .map(|row| {
                if is_default_title(&row.text) {
                    "New session".to_string()
                } else {
                    row.text.clone()
                }
            })
            .unwrap_or_default();
        let model = self.model_name();
        let context = current
            .and_then(|doc| self.context.get(&doc).copied())
            .map(|share| self.motions.follow(Anim::Context, share, Spring::COUNT));
        let sidebar = self.motions.follow(
            Anim::Sidebar,
            f64::from(u8::from(self.settings.sidebar)),
            Spring::GLIDE,
        ) as f32;
        let typing = match self.mode {
            Mode::Picker => self.picker.query_typed(),
            Mode::Chat => !self.editor.is_empty(),
        };
        let mut keys: Vec<String> = Vec::new();
        if self.key_wanted {
            keys.push("ctrl+k enter API key".into());
        }
        let viewed = current;
        if self.mode == Mode::Chat && self.failed.is_some() && self.failed == viewed && !typing {
            keys.push("enter continue".into());
        }
        keys.extend(
            hints(self.mode, typing, self.clock.generating())
                .split(" · ")
                .map(String::from),
        );
        keys.truncate(HINTS);
        let notice = self.notice.clone().map(|text| {
            let fade = self.motions.value(&Anim::Notice).unwrap_or(1.0) as f32;
            let good = text.starts_with('✓');
            (text.trim_start_matches("✓ ").to_string(), good, fade)
        });
        Chrome {
            title,
            folder: home_short(&cwd),
            branch: git::branch(&cwd),
            model,
            thinking: self
                .effort()
                .map(|effort| format!("{} thinking", effort.label())),
            context,
            sessions,
            sidebar,
            hints: keys,
            notice,
            generating: self.clock.generating(),
            can_send: !self.editor.is_empty(),
            effort: self.effort_panel(),
        }
    }

    /// The effort panel as drawn this frame, its thumb and openness gliding.
    fn effort_panel(&mut self) -> Option<EffortPanel> {
        let levels = self.effort_levels();
        if levels.is_empty() {
            return None;
        }
        let selected = self
            .effort()
            .and_then(|effort| levels.iter().position(|level| *level == effort))
            .unwrap_or(0);
        // Compose's DropdownMenuPopup: the same springs in and out.
        let on = f64::from(u8::from(self.effort_open));
        let open = self
            .motions
            .follow(Anim::EffortPanel, on, Spring::FAST_EFFECTS) as f32;
        let scale = self.motions.follow(
            Anim::EffortScale,
            MENU_CLOSED_SCALE + (1.0 - MENU_CLOSED_SCALE) * on,
            Spring::FAST_SPATIAL,
        ) as f32;
        let capital = |text: &str| -> String {
            let mut chars = text.chars();
            chars
                .next()
                .map(|first| first.to_uppercase().chain(chars).collect())
                .unwrap_or_default()
        };
        Some(EffortPanel {
            levels: levels.iter().map(|level| capital(level.label())).collect(),
            selected,
            open: open.clamp(0.0, 1.0),
            scale,
            expanded: self.effort_open,
        })
    }

    /// A job's output as log rows: stdout, then stderr, newest last.
    fn log_lines(job: &shroom_harness::js::Log) -> Vec<(String, Paint)> {
        let mut lines = Vec::new();
        for (text, paint) in [(&job.out, DIM), (&job.err, Paint::fg(NIGHT.error))] {
            let all: Vec<&str> = text.lines().collect();
            let from = all.len().saturating_sub(LOG_LINES);
            for line in &all[from..] {
                lines.push((line.replace('\t', "    "), paint));
            }
        }
        if lines.is_empty() {
            lines.push(("nothing printed yet".to_string(), DIM));
        }
        lines
    }

    /// A terminal job's screen as rows, or None when it is not a
    /// terminal. The parser is fed only the bytes printed since last
    /// frame; when the log is opened at a new size the pty is resized
    /// to match and the stream replays into a fresh parser.
    fn term_rows(log: &JobLog, width: usize) -> Option<Vec<layout::Row>> {
        let cols = width as u16;
        let rows = LOG_ROWS as u16;
        let mut term = log.term.lock().ok()?;
        let resized = term.parser.is_none() || term.cols != cols || term.rows != rows;
        let from = if resized { 0 } else { term.fed };
        let (bytes, total) = log.jobs.term_bytes(&log.id, from)?;
        if resized {
            term.parser = Some(tui_term::vt100::Parser::new(rows, cols, 0));
            term.cols = cols;
            term.rows = rows;
            log.jobs.resize(&log.id, cols, rows);
        }
        term.fed = total;
        let parser = term.parser.as_mut()?;
        parser.process(&Self::onlcr(&bytes));
        Some(Self::screen_rows(parser.screen(), cols, rows))
    }

    /// What a terminal driver with ONLCR on would hand the screen: a
    /// bare newline also returns the carriage. Our ptys run with that
    /// translation off, so programs printing plain newlines would
    /// staircase down the screen without it.
    fn onlcr(bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(bytes.len() + 8);
        for &byte in bytes {
            if byte == b'\n' {
                out.push(b'\r');
            }
            out.push(byte);
        }
        out
    }

    /// A vt100 screen painted into rows: the tui-term widget renders
    /// the cells, consecutive cells sharing a style become one run.
    fn screen_rows(screen: &tui_term::vt100::Screen, cols: u16, rows: u16) -> Vec<layout::Row> {
        use ratatui::widgets::Widget as _;
        let area = ratatui::layout::Rect::new(0, 0, cols, rows);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        tui_term::widget::PseudoTerminal::new(screen).render(area, &mut buf);
        let mut out = Vec::with_capacity(rows as usize);
        for y in 0..rows {
            let mut row: layout::Row = Vec::new();
            for x in 0..cols {
                let cell = &buf[(x, y)];
                if cell.symbol().is_empty() {
                    continue; // the covered half of a wide character
                }
                let paint = Self::cell_paint(cell);
                match row.last_mut() {
                    Some(last) if last.paint == paint => last.text.push_str(cell.symbol()),
                    _ => row.push(layout::run(cell.symbol().to_string(), paint)),
                }
            }
            out.push(row);
        }
        out
    }

    /// A ratatui cell's style as a Paint: colours packed to 0xRRGGBB,
    /// modifiers as flags. Reset foreground is the theme text and
    /// reset background is no fill; reversed swaps the two.
    fn cell_paint(cell: &ratatui::buffer::Cell) -> Paint {
        use ratatui::style::Modifier;
        let style = cell.style();
        let mods = style.add_modifier;
        let mut fg = style.fg.map_or(NIGHT.text, |c| Self::packed(c, NIGHT.text));
        let mut bg = Self::packed_opt(style.bg);
        if mods.contains(Modifier::DIM) {
            fg = Self::dimmed(fg);
        }
        if mods.contains(Modifier::REVERSED) {
            let old_fg = fg;
            fg = bg.unwrap_or(NIGHT.bg);
            bg = Some(old_fg);
        }
        let mut paint = Paint::fg(fg);
        paint.bg = bg;
        paint.bold = mods.contains(Modifier::BOLD);
        paint.italic = mods.contains(Modifier::ITALIC);
        paint.underline = mods.contains(Modifier::UNDERLINED);
        paint.strike = mods.contains(Modifier::CROSSED_OUT);
        paint
    }

    fn dimmed(packed: u32) -> u32 {
        let part = |shift: u32| ((packed >> shift) & 0xff) * 3 / 5;
        (part(16) << 16) | (part(8) << 8) | part(0)
    }

    /// A ratatui colour packed to 0xRRGGBB (reset falls back as given).
    fn packed(color: ratatui::style::Color, reset: u32) -> u32 {
        use ratatui::style::Color;
        match color {
            Color::Reset => reset,
            Color::Rgb(r, g, b) => u32::from(r) << 16 | u32::from(g) << 8 | u32::from(b),
            Color::Indexed(i) => Self::ansi256(i),
            Color::Black => Self::ansi256(0),
            Color::Red => Self::ansi256(1),
            Color::Green => Self::ansi256(2),
            Color::Yellow => Self::ansi256(3),
            Color::Blue => Self::ansi256(4),
            Color::Magenta => Self::ansi256(5),
            Color::Cyan => Self::ansi256(6),
            Color::Gray => Self::ansi256(7),
            Color::DarkGray => Self::ansi256(8),
            Color::LightRed => Self::ansi256(9),
            Color::LightGreen => Self::ansi256(10),
            Color::LightYellow => Self::ansi256(11),
            Color::LightBlue => Self::ansi256(12),
            Color::LightMagenta => Self::ansi256(13),
            Color::LightCyan => Self::ansi256(14),
            Color::White => Self::ansi256(15),
        }
    }

    fn packed_opt(color: Option<ratatui::style::Color>) -> Option<u32> {
        color.and_then(|c| {
            if c == ratatui::style::Color::Reset {
                None
            } else {
                Some(Self::packed(c, 0))
            }
        })
    }

    /// ANSI 256-colour palette entry, packed to 0xRRGGBB.
    fn ansi256(i: u8) -> u32 {
        const SYSTEM: [u32; 16] = [
            0x000000, 0xcd0000, 0x00cd00, 0xcdcd00, 0x0000ee, 0xcd00cd, 0x00cdcd, 0xe5e5e5,
            0x7f7f7f, 0xff0000, 0x00ff00, 0xffff00, 0x5c5cff, 0xff00ff, 0x00ffff, 0xffffff,
        ];
        match i {
            0..=15 => SYSTEM[i as usize],
            16..=231 => {
                let n = u32::from(i - 16);
                let level = |v: u32| if v == 0 { 0 } else { 55 + 40 * v };
                (level(n / 36) << 16) | (level(n % 36 / 6) << 8) | level(n % 6)
            }
            _ => {
                let v = 8 + 10 * u32::from(i - 232);
                (v << 16) | (v << 8) | v
            }
        }
    }

    /// Scrolls the open log: `by` rows up (older; negative goes back down).
    fn scroll_log(&mut self, by: isize) {
        let Some((jobs, id, scroll)) = self
            .log
            .as_ref()
            .map(|log| (log.jobs.clone(), log.id.clone(), log.scroll))
        else {
            return;
        };
        let total = jobs
            .log(&id, LOG_CHARS)
            .map_or(0, |job| Self::log_lines(&job).len());
        let most = total.saturating_sub(LOG_ROWS);
        if let Some(log) = self.log.as_mut() {
            log.scroll = scroll.saturating_add_signed(by).min(most);
        }
    }

    /// A plugin's card: its title, its lines, and how to close it.
    fn dialog_popup(&self, dialog: &shroom_core::Dialog, cols: usize) -> Popup {
        let rows = card_rows(&dialog.lines);
        let widest = rows
            .iter()
            .map(|row| row.chars().count())
            .chain(std::iter::once(dialog.title.chars().count()))
            .max()
            .unwrap_or(0);
        let width = (widest + 4).clamp(24, cols.saturating_sub(6).max(24));
        let lines: Vec<(String, Paint)> = rows
            .into_iter()
            .map(|row| (row, Paint::fg(NIGHT.code)))
            .collect();
        popup::log(
            dialog.title.clone(),
            "esc closes".to_string(),
            &lines,
            width,
            DIALOG_ROWS,
            self.dialog_scroll,
        )
    }

    /// Scrolls the open card: `by` rows up (negative goes back down).
    fn scroll_dialog(&mut self, by: isize) {
        let Some(dialog) = self.dialog.as_ref() else {
            return;
        };
        let most = dialog.lines.len().saturating_sub(DIALOG_ROWS);
        self.dialog_scroll = self.dialog_scroll.saturating_add_signed(by).min(most);
    }

    /// The open job log: its newest lines, `scroll` rows up from its last one
    /// (0 follows it as it prints).
    fn log_popup(&self, log: &JobLog, cols: usize) -> Option<Popup> {
        let job = log.jobs.log(&log.id, LOG_CHARS)?;
        let width = 96.min(cols.saturating_sub(10)).max(24);
        let took = layout::age(job.secs);
        let when = if job.status == "running" {
            format!("running {took}")
        } else {
            format!("{} after {took}", job.status)
        };
        let title = format!("{} · {}", job.id, layout::clip(&job.call, 40));
        // A terminal job shows its screen, escape codes and all.
        if let Some(screen) = Self::term_rows(log, width) {
            return Some(popup::term(title, when, &screen, width));
        }
        let lines = Self::log_lines(&job);
        Some(popup::log(title, when, &lines, width, LOG_ROWS, log.scroll))
    }

    /// The picker as data (None when closed).
    /// The open list as a popup; `offset` is where its view is (in rows,
    /// gliding between whole rows while it scrolls).
    fn picker_popup(&self, cols: usize, offset: f64) -> Option<Popup> {
        // A plugin's card sits over the picker, and over the log.
        if let Some(dialog) = &self.dialog {
            return Some(self.dialog_popup(dialog, cols));
        }
        // The log dialog sits over everything, the picker included.
        if let Some(log) = &self.log {
            return self.log_popup(log, cols);
        }
        if self.mode == Mode::Picker && self.pick == Pick::Rename {
            let width = 56.min(cols.saturating_sub(10));
            return Some(popup::field(
                "rename session".into(),
                &self.picker.query,
                "a name for this session",
                width,
            ));
        }
        if self.mode == Mode::Picker && self.pick == Pick::Key {
            let width = 64.min(cols.saturating_sub(10));
            let name = self.entering_key.clone().unwrap_or_default();
            // Shown as dots: a key on screen ends up in screenshots.
            let hidden = "•".repeat(self.picker.query.chars().count());
            let (title, hint) = if self.claude_login.is_some() {
                (
                    "log in to Claude".to_string(),
                    "sign in in the browser, paste the code it shows",
                )
            } else {
                (format!("api key · {name}"), "paste the key, enter saves it")
            };
            return Some(popup::field(title, &hidden, hint, width));
        }
        (self.mode == Mode::Picker).then(|| {
            // Grid clients show whole rows; pixel clients slide the rows by
            // the fraction and draw one more row coming into view.
            let whole = if self.pixels {
                offset.floor()
            } else {
                offset.round()
            } as usize;
            let shift = if self.pixels {
                (offset - offset.floor()) as f32
            } else {
                0.0
            };
            let window = PICKER_ROWS
                .min(self.picker.len().saturating_sub(whole))
                .max(1);
            let extra = usize::from(shift > 0.0);
            let items: Vec<_> = self
                .picker
                .window(whole, window + extra)
                .into_iter()
                .map(|(index, item)| (index, item.label.clone(), index == self.picker.index()))
                .collect();
            // Sized to its widest entry (not to the filter, so typing never
            // makes it jump); air around it on narrow screens.
            // The widest label (its tab counted as the 2-cell gap) plus the
            // 2-cell lead and the 2 cells of air after it.
            let width = (self.picker.widest() + 4)
                .clamp(48, 110)
                .min(cols.saturating_sub(10));
            let what = match self.pick {
                Pick::Sessions => "sessions",
                Pick::Models => "models",
                Pick::Commands => "commands",
                Pick::Settings => "settings",
                Pick::Rename => "rename",
                Pick::Rewind => "rewind to before",
                Pick::RewindHow => "rewind",
                Pick::Help => "keys and symbols",
                Pick::Key => "api key",
            };
            let title = format!("{what} {}", self.picker.counter());
            let mut popup = popup::picker(
                title,
                &self.picker.query,
                &items,
                width,
                self.picker.len(),
                whole,
            );
            if self.pick == Pick::Models {
                popup.header = Some(self.model_header.clone());
                popup.title = format!("{} · ✻ thinks · ▣ sees images", popup.title);
            }
            if !items.is_empty() {
                popup.window = window;
                popup.shift = shift;
                popup.bar = layout::bar(width, 1, window, self.picker.len(), whole)
                    .map(|bar| bar.with(layout::LIST_BAR));
            }
            // Deleting: the title asks, the doomed row turns red.
            if let Some(id) = self.confirm {
                let name = self
                    .client
                    .app()
                    .docs()
                    .iter()
                    .find(|doc| doc.id == id)
                    .map_or_else(String::new, |doc| doc.title.clone());
                popup.title = format!("delete {name}? y / n");
                for row in popup
                    .rows
                    .iter_mut()
                    .filter(|row| row[0].text.starts_with('▌'))
                {
                    for run in row.iter_mut() {
                        run.paint.fg = NIGHT.error;
                    }
                }
            }
            popup
        })
    }

    /// Shown scroll offset (rows from the bottom), animating every change of
    /// what the transcript shows: scrolling glides, new rows fade in, a
    /// switched session or a relayout fades in as a whole.
    fn animate_transcript(&mut self, doc: Option<DocId>, width: usize, total: usize) -> f64 {
        let now = Seen { doc, width, total };
        let before = self.seen.replace(now);
        let refade = std::mem::take(&mut self.refade);
        match before {
            // A resize re-wraps the same text: it stays put, no flash (as in
            // zeron). Row fades and the scroll motion would replay on the
            // new row numbers, so they settle at once.
            Some(before) if before.doc == doc && before.width != width && !refade => {
                // The selection was in the old rows' cells.
                self.picked = None;
                self.picking = false;
                self.motions.forget_rows();
                self.motions.snap(Anim::Scroll, self.scroll as f64);
            }
            // Another session or a rewound chat: a different picture, fade
            // it in.
            Some(before) if before.doc != doc || refade => {
                // Another picture: the selection's rows are not in it.
                self.picked = None;
                self.picking = false;
                self.motions.forget_rows();
                self.motions.enter(Anim::Content, 0.0, 1.0, Ease::FADE_IN);
                self.motions.snap(Anim::Scroll, self.scroll as f64);
            }
            // Rows arrived (or went): new ones fade in. Scrolled up, the view
            // keeps its place (`scroll` grows with the content) without a jump.
            Some(before) if before.total != total => {
                if total > before.total {
                    for row in before.total..total {
                        self.motions.enter(Anim::Row(row), 0.0, 1.0, Ease::FADE_IN);
                    }
                }
                // At the bottom, a sent prompt moves up to the top: glide
                // there from where the content was (zeron), not a jump.
                if self.scroll == 0 && self.pixels && total > before.total {
                    self.motions
                        .nudge(Anim::Scroll, (total - before.total) as f64);
                }
                if self.scroll > 0 {
                    let grown = total as isize - before.total as isize;
                    self.scroll = self
                        .scroll
                        .saturating_add_signed(grown)
                        .min(self.max_scroll);
                    self.motions.nudge(Anim::Scroll, grown as f64);
                }
            }
            _ => {}
        }
        if self.snap_scroll {
            let scroll = self.scroll.min(self.max_scroll) as f64;
            // Put it there and settle: a terminal has nothing to glide over.
            self.motions.follow(Anim::Scroll, scroll, Spring::GLIDE);
            self.motions.snap(Anim::Scroll, scroll);
            return scroll;
        }
        self.motions
            .follow(Anim::Scroll, self.scroll as f64, Spring::GLIDE)
            .clamp(0.0, self.max_scroll as f64)
    }

    /// The highlight follows the selection: a fresh one fades in.
    fn light_pick(&mut self, popup: &mut Popup) {
        let pick = (self.picker.index(), self.picker.query.clone());
        if self.mode == Mode::Picker && self.seen_pick.as_ref() != Some(&pick) {
            self.seen_pick = Some(pick);
            self.motions.enter(Anim::Pick, 0.0, 1.0, Ease::HOVER_FADE);
        }
        let lit = self.motions.value(&Anim::Pick).unwrap_or(1.0);
        for row in popup.rows.iter_mut() {
            if row.iter().any(|run| run.paint.bg == Some(NIGHT.select)) {
                motion::tint(row, NIGHT.surface, lit);
            }
        }
    }

    /// The popup with its opening (or closing) animation applied: rows
    /// unfold top-down, the highlight fades onto the selected item.
    fn animate_popup(&mut self, cols: usize) -> Option<Popup> {
        // Where the list's view should be (keys pull it to the selection, the
        // wheel pushes it), and where it is on its way there.
        let top = if self.mode == Mode::Picker {
            self.picker.visible(PICKER_ROWS);
            self.picker.top() as f64
        } else {
            0.0
        };
        let opening = self.mode == Mode::Picker && self.last_popup.is_none();
        let offset = self.motions.follow(Anim::List, top, Spring::GLIDE);
        let offset = if opening {
            self.motions.snap(Anim::List, top);
            top
        } else {
            offset
        };
        if self.mode != Mode::Picker {
            self.bars_hovered[layout::LIST_BAR] = false;
        }
        let current = self.picker_popup(cols, offset);
        if self.popup_fx {
            // The client fades it in and out; here it is just open or not.
            self.last_popup = None;
            let mut popup = current?;
            self.light_pick(&mut popup);
            popup.bar = popup.bar.take().map(|bar| self.open_bar(bar));
            popup.open = 1.0;
            return Some(popup);
        }
        let open = f64::from(u8::from(current.is_some()));
        let t = self.motions.ease(Anim::Popup, open, Ease::DIALOG_IN);
        if let Some(popup) = &current {
            if self.motions.value(&Anim::Popup) == Some(open)
                && open > 0.0
                && self.last_popup.is_none()
            {
                // First frame open: start from closed.
                self.motions.enter(Anim::Popup, 0.0, 1.0, Ease::DIALOG_IN);
            }
            self.last_popup = Some(popup.clone());
        }
        let t = self.motions.value(&Anim::Popup).unwrap_or(t);
        let mut popup = match current {
            Some(popup) => popup,
            None if t > 0.02 => self.last_popup.clone()?,
            None => {
                self.last_popup = None;
                return None;
            }
        };
        self.light_pick(&mut popup);
        let fade = t.clamp(0.0, 1.0);
        popup.bar = popup.bar.take().map(|bar| self.open_bar(bar));
        let keep = motion::reveal(popup.rows.len(), t);
        if keep < popup.rows.len() {
            popup.bar = None;
            popup.shift = 0.0;
            popup.window = popup.window.min(keep.saturating_sub(1));
        }
        popup.rows.truncate(keep);
        popup.items.truncate(keep);
        if popup.caret.is_some_and(|(row, _)| row >= keep) {
            popup.caret = None;
        }
        for row in popup.rows.iter_mut() {
            motion::fade(row, NIGHT.surface, fade);
        }
        popup.open = t;
        Some(popup)
    }

    /// The two bottom rows and their click zones: an always-visible
    /// session/model/thinking/context line, then the hint or notice row.
    /// Each fits cols by shortening its flexible fields, never by dropping
    /// the context meter or a notice.
    fn bottom(
        &mut self,
        cols: usize,
        view: &shroom_core::View,
    ) -> (Row, Vec<Zone>, Row, Vec<Zone>) {
        let typing = match self.mode {
            Mode::Picker => self.picker.query_typed(),
            Mode::Chat => !self.editor.is_empty(),
        };
        let selected = view.rows.iter().find(|row| row.selected);
        let session = selected.map_or_else(|| "no session".to_string(), |row| row.text.clone());
        let model = match self.settings.model.split_once('|') {
            Some((_, id)) => id.to_string(),
            None => self
                .settings
                .model
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .to_string(),
        };
        let effort = self.effort().map(|effort| {
            if cols >= 64 {
                format!("{} thinking", effort.label())
            } else {
                effort.label().to_string()
            }
        });
        let viewed = selected.map(|row| row.id);
        let context = viewed
            .and_then(|doc| self.context.get(&doc).copied())
            .map(|share| {
                let share = self.motions.follow(Anim::Context, share, Spring::COUNT);
                (share, cols)
            });
        let (info, info_zones) = info_row(&session, &model, effort.as_deref(), context, cols);
        // A new notice fades in where the hints were.
        if self.notice != self.seen_notice {
            self.seen_notice = self.notice.clone();
            self.motions.enter(Anim::Notice, 0.0, 1.0, Ease::FADE_QUICK);
        }
        let (hints_row, hint_items) = if let Some(notice) = self.notice.clone() {
            let paint = if notice.starts_with('✓') {
                ACCENT
            } else {
                Paint::fg(NIGHT.code)
            };
            let mut row = vec![run(clip_text(&notice, cols), paint)];
            let t = self.motions.value(&Anim::Notice).unwrap_or(1.0);
            if let Some(first) = row.first_mut() {
                motion::fade(std::slice::from_mut(first), NIGHT.bg, t);
            }
            (row, Vec::new())
        } else {
            // Only what matters now: the situational hint first, then the
            // mode's keys, at most HINTS in all.
            let chat = self.mode == Mode::Chat;
            let mut items: Vec<&str> = Vec::new();
            let picker = self.mode == Mode::Picker;
            if picker && self.confirm.is_some() {
                items.push("y delete");
                items.push("any key keeps it");
            }
            if picker && self.pick == Pick::Rename {
                items.extend(["enter save", "esc cancel", "ctrl+u clear"]);
            }
            if picker && self.pick == Pick::Sessions && self.confirm.is_none() {
                items.extend(["enter open", "f2 rename", "del delete", "ctrl+n new"]);
            }
            if picker && self.pick == Pick::Rewind {
                items.extend(["enter choose", "esc cancel"]);
            }
            if self.mode == Mode::Picker && self.pick == Pick::Models {
                items.push("ctrl+k compaction model ⟲");
            }
            if picker
                && self.pick == Pick::Commands
                && self.picked_session().is_some()
                && self.confirm.is_none()
            {
                items.push("del delete");
            }
            if chat && self.failed.is_some() && self.failed == viewed && !typing {
                items.push("enter continue");
            }
            if chat && (self.picked.is_some() || self.editor.selection().is_some()) {
                items.push("ctrl+c copy");
            }
            // What a click would do, while the pointer is over a target.
            match self.hovered.and_then(|row| self.hits.get(row)?.clone()) {
                // A step's body lifts its header; only the header takes a
                // click (the body selects text).
                Some(Hit::Unfold(key)) if self.pointer == self.hovered => {
                    let open = self.step_open(self.viewed_doc(), key);
                    items.push(if open {
                        "click folds the step"
                    } else {
                        "click opens the step · ctrl+o all"
                    });
                }
                Some(Hit::Output(key)) if self.pointer == self.hovered => {
                    let open = self
                        .outputs
                        .get(&self.viewed_doc())
                        .is_some_and(|open| open.contains(&key));
                    items.push(if open {
                        "click folds the output"
                    } else {
                        "click shows the whole output"
                    });
                }
                // The button lights from the whole block; only its head copies.
                Some(Hit::Copy(_)) if self.pointer == self.hovered => {
                    items.push("click copies the code");
                }
                Some(Hit::Starter(_)) if self.pointer == self.hovered => {
                    items.push("click puts it in the prompt");
                }
                Some(Hit::Job(_)) if self.pointer == self.hovered => {
                    items.push(if self.crossed() {
                        "click stops the job"
                    } else {
                        "click shows its log"
                    });
                }
                Some(Hit::Panel(_)) if self.pointer == self.hovered => {
                    items.push("click opens the panel");
                }
                _ => {}
            }
            if chat && self.scroll > 0 && !typing {
                items.push("ctrl+end newest");
            }
            if self.dialog.is_some() {
                // A plugin's card: it takes the keys while it is open.
                items.clear();
                items.extend(["esc close", "↑/↓ scroll", "click closes"]);
            } else if self.log.is_some() {
                // The dialog takes the keys; nothing else does anything.
                items.clear();
                items.extend(["esc close", "↑/↓ scroll", "click closes"]);
            } else {
                items.extend(hints(self.mode, typing, self.clock.generating()).split(" · "));
            }
            items.truncate(HINTS);
            hint_row(&items, cols)
        };
        let zones: Vec<Zone> = hint_items
            .into_iter()
            .filter_map(|(range, item)| binding(&item).map(|(key, mods)| (range, key, mods)))
            .collect();
        (info, info_zones, hints_row, zones)
    }
}

impl Drop for Chat {
    /// A checkpoint queued but not yet written must not die with the chat:
    /// quitting, or a test that drops one and opens the next, waits for it.
    /// Queued file work (log, settings, picks, deletions) lands too.
    fn drop(&mut self) {
        self.flush_writes();
    }
}

/// One thing the store's writer thread does.
enum Save {
    Put(DocId, Slot, String),
    Remove(DocId, Slot),
    /// Wait for everything queued before it to land, then say so.
    Flush(Sender<()>),
}

/// Writes to `store` on a thread of its own, in order. Everything waiting
/// when the thread wakes is one batch, and only the newest write to a slot
/// in that batch is kept: a run in flight can checkpoint many times a second
/// and each would otherwise rewrite the whole session.
///
/// Reads stay direct on the calling thread; they happen at start and when a
/// session is opened, never in the middle of a run's writes.
fn spawn_writer(
    store: Arc<dyn Store>,
    pending: Arc<std::sync::Mutex<HashMap<DocId, usize>>>,
) -> Sender<Save> {
    let (tx, rx) = mpsc::channel::<Save>();
    thread::spawn(move || {
        while let Ok(first) = rx.recv() {
            let mut batch = Vec::new();
            let mut acks: Vec<Sender<()>> = Vec::new();
            match first {
                Save::Flush(ack) => acks.push(ack),
                save => batch.push(save),
            }
            while let Ok(save) = rx.try_recv() {
                match save {
                    Save::Flush(ack) => acks.push(ack),
                    save => batch.push(save),
                }
            }
            let mut latest: HashMap<(DocId, Slot), Option<String>> = HashMap::new();
            let mut taken: HashMap<DocId, usize> = HashMap::new();
            for save in batch {
                match save {
                    Save::Put(doc, slot, text) => {
                        *taken.entry(doc).or_insert(0) += 1;
                        latest.insert((doc, slot), Some(text));
                    }
                    Save::Remove(doc, slot) => {
                        *taken.entry(doc).or_insert(0) += 1;
                        latest.insert((doc, slot), None);
                    }
                    Save::Flush(_) => {}
                };
            }
            for ((doc, slot), text) in latest {
                match text {
                    Some(text) => store.write(doc, slot, &text),
                    None => store.remove(doc, slot),
                }
            }
            // Landed: clear these before telling a waiter, so the waiter
            // sees nothing pending when it wakes.
            {
                let mut waiting = pending.lock().unwrap_or_else(|e| e.into_inner());
                for (doc, count) in taken {
                    if let Some(left) = waiting.get_mut(&doc) {
                        *left = left.saturating_sub(count);
                        if *left == 0 {
                            waiting.remove(&doc);
                        }
                    }
                }
            }
            for ack in acks {
                let _ = ack.send(());
            }
        }
    });
    tx
}

#[cfg(test)]
mod tests {
    use super::{Key, Mods, binding, history};

    #[test]
    fn legacy_files_are_kept_until_saved_and_bulk_dirs_stay() {
        let dir = std::env::temp_dir().join(format!("shroom-migrate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("images")).unwrap();
        std::fs::create_dir_all(dir.join("sessions")).unwrap();
        std::fs::write(dir.join("images/old.png"), b"png").unwrap();
        std::fs::write(dir.join("sessions/a.jsonl"), b"log").unwrap();
        std::fs::write(dir.join("settings.json"), b"{\"a\":1}").unwrap();
        let local = shroom_mesh::Local::open(dir.join("mycelium")).unwrap();
        let app = local.app();
        // An image that only exists in app state is put back before its key goes.
        app.set_bytes("image/only.png", b"bytes");
        super::release_state_images(&app, &dir);
        assert_eq!(
            std::fs::read(dir.join("images/only.png")).unwrap(),
            b"bytes"
        );
        assert!(app.keys_with_prefix("image/").unwrap().is_empty());
        super::migrate_app_files(&app, &dir);
        assert!(dir.join("images/old.png").exists(), "images stay");
        assert!(
            dir.join("sessions/a.jsonl").exists(),
            "legacy sessions stay"
        );
        assert!(!dir.join("settings.json").exists(), "saved file removed");
        assert_eq!(app.get("settings").as_deref(), Some("{\"a\":1}"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_writer_lands_the_last_text_and_waits_when_asked() {
        use shroom_harness::engine::store::{Memory, Store};
        let store = Memory::new();
        let writer = super::spawn_writer(store.clone(), Default::default());
        let ack = || {
            let (tx, done) = std::sync::mpsc::channel();
            writer.send(super::Save::Flush(tx)).unwrap();
            done.recv().unwrap();
        };
        for text in ["one", "two", "three"] {
            writer
                .send(super::Save::Put(1, super::Slot::Live, text.into()))
                .unwrap();
        }
        ack();
        assert_eq!(
            store.read(1, super::Slot::Live).as_deref(),
            Some("three"),
            "the newest text in a batch wins, the older ones are not written"
        );
        writer
            .send(super::Save::Put(1, super::Slot::Live, "four".into()))
            .unwrap();
        writer
            .send(super::Save::Remove(1, super::Slot::Live))
            .unwrap();
        ack();
        assert_eq!(
            store.read(1, super::Slot::Live),
            None,
            "a remove queued after a write still lands after it"
        );
    }

    pub(super) fn sample() -> Vec<super::Segment> {
        use super::Segment;
        vec![
            Segment::Thinking("look at the files\nthen answer".into()),
            Segment::Program {
                title: "read config".into(),
                calls: vec![
                    (
                        shroom_harness::js::Call {
                            id: 0,
                            running: false,
                            verb: "read".into(),
                            target: "Cargo.toml".into(),
                            info: "36 lines".into(),
                            ok: true,
                            output: "[package]\nname = \"shroom\"".into(),
                        },
                        std::time::Instant::now(),
                    ),
                    (
                        shroom_harness::js::Call {
                            id: 1,
                            running: false,
                            verb: "sh".into(),
                            target: "cargo test\t-q".into(),
                            info: "exit 1".into(),
                            ok: false,
                            output: String::new(),
                        },
                        std::time::Instant::now(),
                    ),
                ],
                summary: Some("2 calls · 0.4s · error: tests failed".into()),
            },
            Segment::Text("Resolver is **3**.".into()),
        ]
    }

    #[test]
    fn live_segments_round_trip_through_the_body() {
        use crate::Role::*;
        let body = format!(
            "{}{}",
            crate::user_turn("which resolver?"),
            super::serialize(&sample())
        );
        let lines: Vec<String> = body.lines().map(String::from).collect();
        let roles: Vec<crate::Role> = crate::transcript(&lines)
            .into_iter()
            .map(|line| line.role)
            .collect();
        assert_eq!(
            roles,
            [User, Thinking, Thinking, Program, Call, Call, Assistant]
        );
        let call = crate::transcript(&lines)[5].text.clone();
        assert_eq!(
            call, "✗\tsh\tcargo test -q\texit 1",
            "tabs in fields can't break the format"
        );

        let rows =
            crate::layout::transcript_rows(&lines, 60, None, crate::layout::Fold::all()).rows;
        let text: Vec<String> = rows
            .iter()
            .map(|row| row.iter().map(|run| run.text.as_str()).collect())
            .collect();
        assert!(
            text.iter()
                .any(|row| row.starts_with("✻ look at the files")),
            "{text:#?}"
        );
        assert!(
            text.iter()
                .any(|row| row.starts_with("⏵ read config") && row.trim_end().ends_with("failed")),
            "{text:#?}"
        );
        assert!(
            text.iter()
                .any(|row| row.contains("✗ sh    cargo test -q")
                    && row.trim_end().ends_with("exit 1")),
            "{text:#?}"
        );
        assert!(rows.iter().all(|row| crate::layout::width(row) <= 60));

        let hidden =
            crate::layout::transcript_rows(&lines, 60, None, crate::layout::Fold::default()).rows;
        let hidden: Vec<String> = hidden
            .iter()
            .map(|row| row.iter().map(|run| run.text.as_str()).collect())
            .collect();
        let folded = hidden
            .iter()
            .find(|row| row.starts_with("  ▸ read config"))
            .unwrap_or_else(|| panic!("the program is one row: {hidden:#?}"));
        assert!(folded.contains("2 calls · 0.4s"), "{folded}");
        assert!(folded.contains("1 failed"), "{folded}");
        let thought = hidden
            .iter()
            .find(|row| row.starts_with("  ▸ "))
            .unwrap_or_else(|| panic!("the reasoning is its own row: {hidden:#?}"));
        assert!(
            thought.starts_with("  ▸ look at the files") && thought.contains("words"),
            "{thought}"
        );
        assert!(
            hidden.iter().any(|row| row.contains("Resolver is 3")),
            "the answer stays"
        );
        assert!(
            !hidden.iter().any(|row| row.contains("cargo test")),
            "the calls fold away"
        );
        assert!(
            !hidden.iter().any(|row| row.contains("then answer")),
            "only the reasoning's first line shows"
        );
    }

    #[test]
    fn transcript_text_is_selectable_by_drag_double_and_triple_click() {
        let body = format!("{}hello there world\n", crate::user_turn("hi"),);
        let (chat, dir) = super::motion_tests::chat_in_dir();
        let mut chat = chat.with_mouse().with_reduced_motion(true);
        chat.dispatch(shroom_core::Action::Append(body));
        let frame = chat.frame(80, 20);
        let at = frame
            .rows
            .iter()
            .position(|r| r.iter().any(|run| run.text.contains("hello")))
            .expect("answer shown");
        let line: String = frame.rows[at].iter().map(|run| run.text.as_str()).collect();
        // In cells, not bytes (the answer marker is one cell, three bytes).
        let col = line[..line.find("there").unwrap()].chars().count();
        // Drag over "there".
        chat.click(at, col, 1, super::Mods::default());
        chat.drag(at, col + 5);
        assert_eq!(chat.release().as_deref(), Some("there"));
        // The selection is painted.
        let frame = chat.frame(80, 20);
        assert!(
            frame.rows[at]
                .iter()
                .any(|run| run.text == "there" && run.paint.bg == Some(crate::NIGHT.select)),
            "{:?}",
            frame.rows[at]
        );
        // Double click: the word; triple: the line.
        chat.click(at, col + 1, 2, super::Mods::default());
        assert_eq!(chat.release().as_deref(), Some("there"));
        chat.click(at, col + 1, 3, super::Mods::default());
        assert_eq!(chat.release().as_deref(), Some("hello there world"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn copying_a_wrapped_paragraph_joins_its_rows_and_keeps_line_ends() {
        let para = "one two three four five six seven eight nine ten eleven twelve thirteen";
        let body = format!(
            "{}{para}\n\n- first item that also wraps past the narrow column here\n",
            crate::user_turn("hi"),
        );
        let (chat, dir) = super::motion_tests::chat_in_dir();
        let mut chat = chat.with_mouse().with_reduced_motion(true);
        chat.dispatch(shroom_core::Action::Append(body));
        let frame = chat.frame(40, 30);
        let line =
            |r: &crate::layout::Row| r.iter().map(|run| run.text.as_str()).collect::<String>();
        let first = frame
            .rows
            .iter()
            .position(|r| line(r).contains("one two"))
            .expect("answer shown");
        let last = frame
            .rows
            .iter()
            .position(|r| line(r).contains("past"))
            .expect("item shown");
        assert!(last > first + 2, "the paragraph wraps");
        // Triple click: the whole wrapped paragraph, one line.
        chat.click(first + 1, 4, 3, super::Mods::default());
        assert_eq!(chat.release().as_deref(), Some(para));
        // A drag over both: the paragraph, a real line end, the item joined.
        chat.click(first, 0, 1, super::Mods::default());
        chat.drag(last + 1, 39);
        let text = chat.release().expect("selected");
        assert!(text.starts_with(para), "{text:?}");
        assert!(
            text.contains("first item that also wraps past the narrow column here"),
            "{text:?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn switching_sessions_drops_the_transcript_selection() {
        let (chat, dir) = super::motion_tests::chat_in_dir();
        let mut chat = chat.with_mouse().with_reduced_motion(true);
        chat.dispatch(shroom_core::Action::Append(format!(
            "{}hello there world\n",
            crate::user_turn("hi")
        )));
        let frame = chat.frame(80, 20);
        let at = frame
            .rows
            .iter()
            .position(|r| r.iter().any(|run| run.text.contains("hello")))
            .expect("answer shown");
        chat.click(at, 4, 3, super::Mods::default());
        assert!(chat.release().is_some());
        let first = chat.client.app().selected().expect("a session").id;
        chat.dispatch(shroom_core::Action::New);
        chat.frame(80, 20);
        assert_eq!(chat.picked, None, "the other session has no selection");
        chat.open_session(first);
        let frame = chat.frame(80, 20);
        assert!(
            frame
                .rows
                .iter()
                .flatten()
                .all(|run| run.paint.bg != Some(crate::NIGHT.select)),
            "no stale highlight"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_pointer_lifts_the_row_it_is_over() {
        let body = format!(
            "{}{}",
            crate::user_turn("which resolver?"),
            super::serialize(&sample())
        );
        let (chat, dir) = super::motion_tests::chat_in_dir();
        let mut chat = chat.with_mouse().with_reduced_motion(true);
        chat.dispatch(shroom_core::Action::Append(body));
        let line =
            |row: &crate::layout::Row| row.iter().map(|run| run.text.as_str()).collect::<String>();
        let frame = chat.frame(80, 24);
        let at = frame
            .rows
            .iter()
            .position(|row| line(row).starts_with("  ▸ read config"))
            .expect("folded");
        let prompt = frame
            .rows
            .iter()
            .position(|row| line(row).contains("which resolver?"))
            .expect("prompt shown");
        // The pointer arrives: the row gets a band and its mark the accent.
        assert!(chat.hover_row(at, 4), "a click target lights up");
        let frame = chat.frame(80, 24);
        let row = &frame.rows[at];
        assert_eq!(row[0].text, "  ", "folded steps sit in");
        assert_eq!(row[1].text, "▸ ");
        assert_eq!(row[1].paint.fg, crate::NIGHT.accent, "the mark lights up");
        assert!(
            row.iter()
                .all(|run| run.paint.bg == Some(crate::NIGHT.surface)),
            "a band under it: {row:?}"
        );
        // The same row: nothing to redraw.
        assert!(!chat.hover_row(at, 4));
        // A row that does nothing on a click lets go of the band.
        assert!(chat.hover_row(prompt, 4), "the highlight moves off");
        assert_eq!(chat.hovered, None);
        assert!(!chat.hover_row(prompt, 4), "and settles");
        let frame = chat.frame(80, 24);
        assert!(
            frame.rows[at]
                .iter()
                .all(|run| run.paint.bg != Some(crate::NIGHT.surface)),
            "the band is gone"
        );
        assert!(!chat.unhover(), "nothing was hovered");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_code_panel_lights_its_copy_button_under_the_pointer() {
        let body = format!(
            "{}{}",
            crate::user_turn("show me"),
            "Here:\n\n```sh\ncargo test\ncargo fmt\n```\n"
        );
        let (chat, dir) = super::motion_tests::chat_in_dir();
        let mut chat = chat.with_mouse().with_reduced_motion(true);
        chat.dispatch(shroom_core::Action::Append(body));
        let line =
            |row: &crate::layout::Row| row.iter().map(|run| run.text.as_str()).collect::<String>();
        let frame = chat.frame(80, 24);
        let at = frame
            .rows
            .iter()
            .position(|row| line(row).contains("cargo test"))
            // The header is the row above the first code line.
            .map(|row| row - 1)
            .expect("the panel is shown");
        let dim = frame.rows[at]
            .iter()
            .position(|run| run.text == "copy")
            .expect("a mouse client labels the button");
        assert_eq!(frame.rows[at][dim].paint.bg, Some(crate::NIGHT.surface));
        // Hover: the two spaces around the word become one chip.
        assert!(chat.hover_row(at, 4));
        let frame = chat.frame(80, 24);
        let chip = &frame.rows[at];
        assert_eq!(
            chip.iter()
                .filter(|run| run.text == "copy")
                .map(|run| run.paint)
                .collect::<Vec<_>>(),
            [crate::layout::Paint::fg(crate::NIGHT.bg)
                .on(crate::NIGHT.accent)
                .bold()],
            "the button lights: {chip:?}"
        );
        // The whole block lights the button, not only the head: the highlight
        // stays on the head, and only the hint under it changes.
        let code = at + 1;
        assert!(chat.hover_row(code, 4));
        assert_eq!(chat.pointer, Some(code));
        let frame = chat.frame(80, 24);
        let hint: String = frame.rows[frame.status]
            .iter()
            .map(|run| run.text.as_str())
            .collect();
        assert!(!hint.contains("copies the code"), "{hint}");
        let frame = chat.frame(80, 24);
        assert!(
            frame.rows[at]
                .iter()
                .any(|run| run.text == "copy" && run.paint.bg == Some(crate::NIGHT.accent)),
            "the head's button stays lit: {:?}",
            frame.rows[at]
        );
        // A click on a code line selects text, it does not copy the block.
        let selected = chat.click(code, 45, 1, super::Mods::default());
        assert!(!matches!(selected, super::Outcome::Copy(_)), "{selected:?}");
        // A click on the head copies, hovered or not.
        let outcome = chat.click(at, 70, 1, super::Mods::default());
        assert!(
            matches!(outcome, super::Outcome::Copy(ref code) if code == "cargo test\ncargo fmt"),
            "{outcome:?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn clicks_outside_a_rows_text_miss_it() {
        let body = format!(
            "{}{}",
            crate::user_turn("which resolver?"),
            super::serialize(&sample())
        );
        let (chat, dir) = super::motion_tests::chat_in_dir();
        let mut chat = chat.with_mouse().with_reduced_motion(true);
        chat.dispatch(shroom_core::Action::Append(body));
        let texts = |chat: &mut super::Chat| -> (Vec<String>, usize, usize) {
            let frame = chat.frame(120, 24);
            let margin = frame.column.start;
            let cols = frame.column.end - frame.column.start;
            (
                frame
                    .rows
                    .iter()
                    .map(|r| r.iter().map(|run| run.text.as_str()).collect())
                    .collect(),
                margin,
                cols,
            )
        };
        let (rows, margin, cols) = texts(&mut chat);
        assert!(
            margin > 8,
            "the wide window centers the column: margin {margin}"
        );
        let at = rows
            .iter()
            .position(|r| r.contains("▸ read config"))
            .expect("a folded step");
        let frame = chat.frame(120, 24);
        let width = crate::layout::trimmed_width(&frame.rows[at]) - margin;
        assert!(
            width + 1 < cols,
            "the probes stay inside the column: width {width} cols {cols}"
        );
        assert_eq!(
            frame.cursors[at],
            vec![(margin..margin + width, super::Cursor::Pointer)],
            "the pointer span ends at the text"
        );
        // In the gutter beside the column: no toggle.
        chat.click(at, margin - 2, 1, super::Mods::default());
        let (rows, _, _) = texts(&mut chat);
        assert!(
            rows[at].contains("▸ read config"),
            "gutter click misses: {}",
            rows[at]
        );
        // In the empty cells right of the text, inside the column: no toggle.
        chat.click(at, margin + width + 1, 1, super::Mods::default());
        let (rows, _, _) = texts(&mut chat);
        assert!(
            rows[at].contains("▸ read config"),
            "past-the-text click misses: {}",
            rows[at]
        );
        // On the text itself: toggles.
        chat.click(at, margin + 4, 1, super::Mods::default());
        let (rows, _, _) = texts(&mut chat);
        assert!(
            rows.iter().any(|r| r.contains("▾ read config")),
            "text click opens the step"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_running_calls_tail_shows_until_it_lands() {
        let (chat, dir) = super::motion_tests::chat_in_dir();
        let mut chat = chat.with_mouse().with_reduced_motion(true);
        chat.apply(super::AgentUpdate::Program {
            title: "resolve".into(),
        });
        chat.apply(super::AgentUpdate::CallProgress(
            "compiling shroom v0.1.0\nwarning: unused\n".into(),
        ));
        let texts = |chat: &mut super::Chat| -> Vec<String> {
            chat.frame(80, 24)
                .rows
                .iter()
                .map(|r| r.iter().map(|run| run.text.as_str()).collect())
                .collect()
        };
        let rows = texts(&mut chat);
        assert!(
            rows.iter().any(|t| t.contains("compiling shroom")),
            "the tail is pinned"
        );
        assert!(
            rows.iter().any(|t| t.contains("warning: unused")),
            "the whole tail is pinned"
        );
        chat.apply(super::AgentUpdate::Call(shroom_harness::js::Call {
            id: 1,
            running: false,
            verb: "sh".into(),
            target: "cargo build".into(),
            info: "ok".into(),
            ok: true,
            output: String::new(),
        }));
        let rows = texts(&mut chat);
        assert!(
            !rows.iter().any(|t| t.contains("compiling shroom")),
            "the tail clears when the call lands"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_pointer_lights_a_step_header_from_its_body() {
        let body = format!(
            "{}{}",
            crate::user_turn("which resolver?"),
            super::serialize(&sample())
        );
        let (chat, dir) = super::motion_tests::chat_in_dir();
        let mut chat = chat.with_mouse().with_reduced_motion(true);
        chat.dispatch(shroom_core::Action::Append(body));
        let rows = |chat: &mut super::Chat| -> Vec<String> {
            let frame = chat.frame(80, 20);
            frame
                .rows
                .iter()
                .map(|r| r.iter().map(|run| run.text.as_str()).collect())
                .collect()
        };
        let hint = |chat: &mut super::Chat| -> String {
            let frame = chat.frame(80, 20);
            frame.rows[frame.status]
                .iter()
                .map(|run| run.text.as_str())
                .collect()
        };
        let at = rows(&mut chat)
            .iter()
            .position(|r| r.starts_with("  ▸ read config"))
            .expect("a folded step");
        assert!(chat.hover_row(at, 4));
        assert!(
            hint(&mut chat).contains("click opens the step"),
            "{}",
            hint(&mut chat)
        );
        // Opened, the header stays the target: the pointer anywhere in the
        // step lifts it, and only on it does the hint say what a click does.
        chat.click(at, 4, 1, super::Mods::default());
        let open = rows(&mut chat);
        let head = open
            .iter()
            .position(|r| r.starts_with("  ▾ read config"))
            .expect("an open step");
        let body_row = open
            .iter()
            .position(|r| r.starts_with("  │ ") && r.contains("cargo test"))
            .expect("what it did, on the step's gutter");
        assert!(chat.hover_row(body_row, 4));
        assert_eq!(
            chat.hovered,
            Some(head),
            "the header lifts: lights {:?} body {body_row} head {head}",
            chat.lights
        );
        assert_eq!(chat.pointer, Some(body_row));
        assert!(
            !hint(&mut chat).contains("click"),
            "the body copies and selects, it does not fold: {}",
            hint(&mut chat)
        );
        assert!(chat.hover_row(head, 4));
        assert!(
            hint(&mut chat).contains("click folds the step"),
            "{}",
            hint(&mut chat)
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A long chat of the sample turn, scrolled up into the middle.
    fn long_chat(reduced: bool) -> super::Chat {
        let turn = format!(
            "{}{}",
            crate::user_turn("which resolver?"),
            super::serialize(&sample())
        );
        let (chat, _dir) = super::motion_tests::chat_in_dir();
        let mut chat = chat.with_mouse().with_reduced_motion(reduced);
        chat.dispatch(shroom_core::Action::Append(turn.repeat(8)));
        chat.frame(80, 20);
        chat.scroll_by(30);
        chat
    }

    fn screen_text(frame: &super::Frame) -> Vec<String> {
        frame
            .rows
            .iter()
            .map(|r| r.iter().map(|run| run.text.as_str()).collect())
            .collect()
    }

    /// Each append lands differently: a prompt posted, its answer
    /// landing under it, the next prompt posted. The spliced cached
    /// layout must end up exactly the layout of the whole body -- in
    /// particular the previous answer must survive posting the next
    /// prompt (it used to splice at the previous turn last anchor,
    /// in raw-line space, and drop everything from there).
    #[test]
    fn posting_a_new_prompt_keeps_the_previous_answer() {
        let (chat, dir) = super::motion_tests::chat_in_dir();
        let mut chat = chat.with_reduced_motion(true);
        let stamp = |prompt: &str| {
            format!(
                "{}{}",
                crate::clock_line(std::time::SystemTime::now()),
                crate::user_turn(prompt)
            )
        };
        let first_prompt = stamp("first question");
        let first_answer = "The previous answer lives here.\n\n".to_string();
        let second_prompt = stamp("second question");
        let second_answer = "The second answer lands here.\n\n".to_string();
        let shows = |rows: &[String], text: &str| rows.iter().any(|r| r.contains(text));
        // The prompt alone, then its answer landing under it.
        chat.dispatch(shroom_core::Action::Append(first_prompt.clone()));
        chat.frame(80, 24);
        chat.dispatch(shroom_core::Action::Append(first_answer.clone()));
        let landed = screen_text(&chat.frame(80, 24));
        assert!(
            shows(&landed, "previous answer lives") && shows(&landed, "first question"),
            "the landed answer splices under its prompt: {landed:#?}"
        );
        // The next prompt posted on top of it.
        chat.dispatch(shroom_core::Action::Append(second_prompt.clone()));
        let after = screen_text(&chat.frame(80, 24));
        assert!(
            shows(&after, "previous answer lives"),
            "the previous answer survives posting the next prompt: {after:#?}"
        );
        assert!(
            shows(&after, "second question"),
            "the new prompt is on screen too: {after:#?}"
        );
        chat.dispatch(shroom_core::Action::Append(second_answer.clone()));
        let both = screen_text(&chat.frame(80, 24));
        assert!(
            shows(&both, "previous answer lives") && shows(&both, "second answer lands"),
            "both answers on screen at the end: {both:#?}"
        );
        let _ = std::fs::remove_dir_all(dir);
        // And the spliced result is the whole-body layout, row for row:
        // a fresh chat given the same body in one append frames alike.
        let (chat, dir) = super::motion_tests::chat_in_dir();
        let mut chat = chat.with_reduced_motion(true);
        chat.dispatch(shroom_core::Action::Append(format!(
            "{first_prompt}{first_answer}{second_prompt}{second_answer}"
        )));
        let whole = screen_text(&chat.frame(80, 24));
        assert_eq!(both, whole, "spliced appends lay out like the whole body");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_step_folds_and_opens_in_place_when_scrolled_up() {
        let mut chat = long_chat(true);
        let rows = screen_text(&chat.frame(80, 20));
        let at = rows
            .iter()
            .position(|r| r.starts_with("  ▸ read config"))
            .unwrap_or_else(|| panic!("a folded step on screen: {rows:#?}"));
        let above: Vec<String> = rows[..at].to_vec();
        chat.click(at, 4, 1, super::Mods::default());
        let open = screen_text(&chat.frame(80, 20));
        assert!(
            open[at].starts_with("  ▾ read config"),
            "the header stays put: {open:#?}"
        );
        // An open step takes a blank row above its header; the rest above
        // it just makes room for that.
        let solid = |rows: &[String]| -> Vec<String> {
            rows.iter()
                .filter(|r| !r.trim().is_empty())
                .cloned()
                .collect()
        };
        let (was, now) = (solid(&above), solid(&open[..at]));
        assert!(
            was.ends_with(&now[now.len().saturating_sub(was.len() - 1)..]),
            "{now:#?}"
        );
        chat.click(at, 4, 1, super::Mods::default());
        let closed = screen_text(&chat.frame(80, 20));
        assert_eq!(closed, rows, "closed again, exactly where it was");
        // The reader's scrolling is theirs again afterwards.
        chat.scroll_by(3);
        let moved = screen_text(&chat.frame(80, 20));
        assert_eq!(moved[at + 3], rows[at], "scrolls as ever");
    }

    #[test]
    fn a_step_unrolls_a_row_at_a_time_under_its_header() {
        let mut chat = long_chat(false);
        let t0 = std::time::Instant::now();
        let mut ms = 0;
        let mut frame = |chat: &mut super::Chat| {
            ms += 16;
            screen_text(&chat.frame_at(80, 20, t0 + std::time::Duration::from_millis(ms)))
        };
        // Let the scroll settle.
        for _ in 0..80 {
            frame(&mut chat);
        }
        let rows = frame(&mut chat);
        let at = rows
            .iter()
            .position(|r| r.starts_with("  ▸ read config"))
            .expect("a folded step");
        // The answer under the step.
        let next = rows[at + 1..]
            .iter()
            .find(|r| r.starts_with("● "))
            .expect("the answer under the step")
            .clone();
        let gap = rows[at + 1..].iter().position(|r| *r == next).unwrap();
        chat.click(at, 4, 1, super::Mods::default());
        let mut seen = Vec::new();
        for _ in 0..40 {
            let rows = frame(&mut chat);
            assert!(rows[at].starts_with("  ▾ read config"), "{rows:#?}");
            seen.push(
                rows.iter()
                    .skip(at + 1)
                    .position(|r| *r == next)
                    .unwrap_or(usize::MAX),
            );
        }
        assert!(
            seen.windows(2).all(|w| w[0] <= w[1]),
            "only grows: {seen:?}"
        );
        assert!(
            seen[0] < *seen.last().unwrap(),
            "over several frames: {seen:?}"
        );
        assert!(
            seen.iter().any(|&n| n > 0 && n < *seen.last().unwrap()),
            "{seen:?}"
        );
        // And rolls back up.
        chat.click(at, 4, 1, super::Mods::default());
        let mut back = Vec::new();
        for _ in 0..40 {
            let rows = frame(&mut chat);
            back.push(
                rows.iter()
                    .skip(at + 1)
                    .position(|r| *r == next)
                    .unwrap_or(usize::MAX),
            );
        }
        assert!(
            back.windows(2).all(|w| w[0] >= w[1]),
            "only shrinks: {back:?}"
        );
        assert_eq!(*back.last().unwrap(), gap, "folded: {back:?}");
        assert_eq!(frame(&mut chat), rows, "exactly as before");
    }

    #[test]
    fn ctrl_o_keeps_the_top_of_the_view_in_place() {
        let mut chat = long_chat(true);
        let rows = screen_text(&chat.frame(80, 20));
        let top = rows
            .iter()
            .position(|r| !r.trim().is_empty())
            .expect("something on screen");
        let ctrl = super::Mods {
            ctrl: true,
            ..super::Mods::default()
        };
        chat.key(super::Key::Char('o'), ctrl);
        let open = screen_text(&chat.frame(80, 20));
        let first = rows[top..]
            .iter()
            .position(|r| r.starts_with("  ▸ ") || r.starts_with("> "))
            .map(|i| i + top);
        if let Some(first) = first.filter(|&i| rows[i].starts_with("> ")) {
            assert_eq!(open[first], rows[first], "the prompt stays: {open:#?}");
        }
        chat.key(super::Key::Char('o'), ctrl);
        let back = screen_text(&chat.frame(80, 20));
        assert_eq!(
            back[top..top + 3],
            rows[top..top + 3],
            "folded again in place"
        );
    }

    #[test]
    fn a_click_on_a_call_opens_its_whole_output() {
        let body = format!(
            "{}{}",
            crate::user_turn("which resolver?"),
            super::serialize(&sample())
        );
        let (chat, _dir) = super::motion_tests::chat_in_dir();
        let mut chat = chat.with_mouse().with_reduced_motion(true);
        chat.dispatch(shroom_core::Action::Append(body));
        let text = |chat: &mut super::Chat| -> Vec<String> {
            let frame = chat.frame(80, 24);
            frame
                .rows
                .iter()
                .map(|r| r.iter().map(|run| run.text.as_str()).collect())
                .collect()
        };
        let rows = text(&mut chat);
        let at = rows
            .iter()
            .position(|r| r.starts_with("  ▸ read config"))
            .expect("folded");
        chat.click(at, 4, 1, super::Mods::default());
        let rows = text(&mut chat);
        let call = rows
            .iter()
            .position(|r| r.contains("read  Cargo.toml"))
            .unwrap_or_else(|| panic!("{rows:#?}"));
        assert!(
            rows[call + 1].contains("⎿ [package]") && rows[call + 1].contains("+1 line"),
            "one line of what it read: {rows:#?}"
        );
        assert!(!rows.iter().any(|r| r.contains("name = ")));
        // A click on the gist opens it all.
        chat.click(call + 1, 8, 1, super::Mods::default());
        let rows = text(&mut chat);
        let call = rows
            .iter()
            .position(|r| r.contains("read  Cargo.toml"))
            .unwrap_or_else(|| panic!("{rows:#?}"));
        assert!(rows[call + 2].contains("name = \"shroom\""), "{rows:#?}");
        // And one on the call folds it again.
        chat.click(call, 8, 1, super::Mods::default());
        let rows = text(&mut chat);
        assert!(!rows.iter().any(|r| r.contains("name = ")), "{rows:#?}");
        assert!(rows.iter().any(|r| r.contains("+1 line")), "{rows:#?}");
    }

    #[test]
    fn finished_work_folds_and_opens_on_click_or_ctrl_o() {
        let body = format!(
            "{}{}",
            crate::user_turn("which resolver?"),
            super::serialize(&sample())
        );
        let (chat, dir) = super::motion_tests::chat_in_dir();
        let mut chat = chat.with_mouse().with_reduced_motion(true);
        chat.dispatch(shroom_core::Action::Append(body));
        let text = |chat: &mut super::Chat| -> Vec<String> {
            let frame = chat.frame(80, 20);
            frame
                .rows
                .iter()
                .map(|r| r.iter().map(|run| run.text.as_str()).collect())
                .collect()
        };
        let rows = text(&mut chat);
        let at = rows
            .iter()
            .position(|r| r.starts_with("  ▸ read config"))
            .expect("folded");
        assert!(
            rows.iter()
                .any(|r| r.starts_with("  ▸ look at the files") && r.contains("words")),
            "the reasoning is a step of its own: {rows:#?}"
        );
        assert!(
            !rows.iter().any(|r| r.contains("then answer")),
            "only its first line"
        );
        // A click opens that step alone: the reasoning above stays folded.
        chat.click(at, 4, 1, super::Mods::default());
        let open = text(&mut chat);
        let head = open
            .iter()
            .position(|r| r.starts_with("  ▾ read config"))
            .unwrap_or_else(|| panic!("{open:#?}"));
        assert!(
            open[head + 1].starts_with("  │ "),
            "the body sits right under its header, on a gutter: {open:#?}"
        );
        assert!(
            !open.iter().any(|r| r.starts_with("⏵ read config")),
            "the header is the title: {open:#?}"
        );
        assert!(open.iter().any(|r| r.contains("│ ✗ sh    cargo test -q")));
        assert!(
            open.iter().any(|r| r.starts_with("  ▸ look at the files")),
            "the other step is untouched: {open:#?}"
        );
        let at = open
            .iter()
            .position(|r| r.starts_with("  ▾ read config"))
            .unwrap_or_else(|| panic!("an open run has a ▾ header: {open:#?}"));
        chat.click(at, 4, 1, super::Mods::default());
        assert!(
            text(&mut chat)
                .iter()
                .any(|r| r.starts_with("  ▸ read config")),
            "closed again"
        );
        // And opening the reasoning leaves the program folded.
        let thinking = rows
            .iter()
            .position(|r| r.starts_with("  ▸ look at the files"))
            .expect("a reasoning step");
        chat.click(thinking, 4, 1, super::Mods::default());
        let one = text(&mut chat);
        assert!(
            one.iter().any(|r| r.starts_with("  │ look at the files")),
            "{one:#?}"
        );
        assert!(
            one.iter().any(|r| r.starts_with("  ▸ read config")),
            "the program stays folded: {one:#?}"
        );
        // ctrl+o shows everything.
        chat.key(
            super::Key::Char('o'),
            super::Mods {
                ctrl: true,
                ..super::Mods::default()
            },
        );
        assert!(
            text(&mut chat)
                .iter()
                .any(|r| r.starts_with("✻ look at the files"))
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A prompt typed while the agent worked looks the same in the turn in
    /// flight as it does once that turn is stored: a band with its `>`.
    #[test]
    fn a_queued_prompt_shows_like_any_prompt() {
        use shroom_harness::engine::Update;
        let (chat, dir) = super::motion_tests::chat_in_dir();
        let mut chat = chat.with_reduced_motion(true);
        chat.paste("go");
        chat.key(super::Key::Enter, super::Mods::default());
        chat.live.clear();
        chat.apply(Update::Text("working on it\n".into()));
        chat.apply(Update::Steered("also check the tests".into()));
        chat.apply(Update::Text("checking the tests too\n".into()));
        let rows = |chat: &mut super::Chat| -> Vec<(String, Option<u32>)> {
            let frame = chat.frame(80, 30);
            frame
                .rows
                .iter()
                .map(|r| {
                    (
                        r.iter().map(|run| run.text.as_str()).collect(),
                        r.first().and_then(|run| run.paint.bg),
                    )
                })
                .collect()
        };
        let band = |rows: &[(String, Option<u32>)], prompt: &str| {
            rows.iter()
                .find(|(text, _)| text.contains(prompt))
                .cloned()
                .unwrap_or_else(|| panic!("{prompt}: {rows:#?}"))
        };
        let live = rows(&mut chat);
        let (first, first_bg) = band(&live, "> go");
        let (queued, queued_bg) = band(&live, "also check the tests");
        assert!(queued.starts_with("> also check the tests"), "{live:#?}");
        assert_eq!(queued_bg, first_bg, "the same band");
        assert!(first_bg.is_some());
        let answer = live
            .iter()
            .position(|(text, _)| text.contains("checking the tests too"))
            .unwrap();
        assert!(
            live[answer].0.starts_with("● "),
            "a fresh answer under it: {live:#?}"
        );
        let _ = first;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_live_turns_finished_steps_take_the_pointer_and_open_on_click() {
        use shroom_harness::engine::Update;
        let (chat, dir) = super::motion_tests::chat_in_dir();
        let mut chat = chat.with_mouse().with_reduced_motion(true);
        chat.paste("go");
        chat.key(super::Key::Enter, super::Mods::default());
        chat.live.clear();
        chat.apply(Update::Thinking("first I look\n".into()));
        chat.apply(Update::Program {
            title: "Read the config".into(),
        });
        chat.apply(Update::ProgramDone {
            calls: 1,
            secs: 0.2,
            error: None,
        });
        chat.apply(Update::Thinking("now I know\n".into()));
        chat.apply(Update::Program {
            title: "Run the tests".into(),
        });
        let frame = chat.frame(80, 30);
        let rows: Vec<String> = frame
            .rows
            .iter()
            .map(|r| r.iter().map(|run| run.text.as_str()).collect())
            .collect();
        let at = rows
            .iter()
            .position(|row| row.starts_with("  ▸ Read the config"))
            .unwrap_or_else(|| panic!("the step in flight is one row: {rows:#?}"));
        assert_ne!(
            frame.rows[at][0].paint.bg,
            Some(crate::NIGHT.surface),
            "no band until the pointer is on it"
        );

        assert!(chat.hover_row(at, 4), "the finished step takes the hover");
        let frame = chat.frame(80, 30);
        assert_eq!(
            frame.rows[at][0].paint.bg,
            Some(crate::NIGHT.surface),
            "the band lands on the step in flight"
        );

        let outcome = chat.click(at, 4, 1, super::Mods::default());
        assert!(matches!(outcome, super::Outcome::Redraw));
        let rows: Vec<String> = chat
            .frame(80, 30)
            .rows
            .iter()
            .map(|r| r.iter().map(|run| run.text.as_str()).collect())
            .collect();
        assert!(
            rows.iter()
                .any(|row| row.starts_with("  ▾ Read the config")),
            "the click opened that step alone: {rows:#?}"
        );
        assert!(
            rows.iter().any(|row| row.starts_with("  ▸ first I look")),
            "the others stay folded: {rows:#?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_answer_in_flight_shows_only_its_current_step() {
        use shroom_harness::engine::Update;
        let (chat, dir) = super::motion_tests::chat_in_dir();
        let mut chat = chat.with_reduced_motion(true);
        chat.paste("go");
        chat.key(super::Key::Enter, super::Mods::default());
        chat.live.clear();
        chat.apply(Update::Thinking("first I look\n".into()));
        chat.apply(Update::Program {
            title: "Read the config".into(),
        });
        chat.apply(Update::ProgramDone {
            calls: 1,
            secs: 0.2,
            error: None,
        });
        chat.apply(Update::Thinking("now I know\n".into()));
        chat.apply(Update::Program {
            title: "Run the tests".into(),
        });
        let frame = chat.frame(80, 30);
        let rows: Vec<String> = frame
            .rows
            .iter()
            .map(|r| r.iter().map(|run| run.text.as_str()).collect())
            .collect();
        assert!(
            rows.iter().any(|r| r.starts_with("  ▸ Read the config")),
            "a done step is one row: {rows:#?}"
        );
        assert!(
            rows.iter().any(|r| r.starts_with("⏵ Run the tests")),
            "the current step is open: {rows:#?}"
        );
        assert!(
            rows.iter().any(|r| r.starts_with("  ▸ first I look")),
            "old reasoning reads as its first line: {rows:#?}"
        );
        // While reasoning streams, its newest lines show under one header.
        chat.apply(Update::ProgramDone {
            calls: 0,
            secs: 0.1,
            error: None,
        });
        chat.apply(Update::Thinking("one\ntwo\nthree\nfour\nfive\n".into()));
        let frame = chat.frame(80, 30);
        let rows: Vec<String> = frame
            .rows
            .iter()
            .map(|r| r.iter().map(|run| run.text.as_str()).collect())
            .collect();
        assert!(
            rows.iter().any(|r| r.starts_with("✻ thinking…")),
            "{rows:#?}"
        );
        assert!(
            rows.iter().any(|r| r.trim() == "five") && !rows.iter().any(|r| r.trim() == "one"),
            "last lines only: {rows:#?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_empty_session_welcomes_and_explains() {
        let (chat, dir) = super::motion_tests::chat_in_dir();
        let mut chat = chat.with_reduced_motion(true);
        let frame = chat.frame(80, 24);
        let welcome = frame.welcome.expect("an empty session shows a welcome");
        assert_eq!(welcome.starters.len(), 3);
        assert!(!welcome.folder.is_empty());
        let text: Vec<String> = frame
            .rows
            .iter()
            .map(|r| r.iter().map(|run| run.text.as_str()).collect())
            .collect();
        assert!(
            text.iter().any(|row| row.starts_with("Working in")),
            "terminal gets it as rows: {text:#?}"
        );
        assert!(text.iter().any(|row| row.contains("f1 lists every key")));
        // A starter becomes the prompt; once there is a turn, no welcome.
        chat.use_starter(1);
        assert_eq!(chat.editor.text(), "Find and fix a failing test");
        chat.dispatch(one_turn());
        assert!(chat.frame(80, 24).welcome.is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    fn one_turn() -> shroom_core::Action {
        shroom_core::Action::Append(format!("{}an answer\n\n", crate::user_turn("hi")))
    }

    #[test]
    fn f1_lists_keys_and_symbols_and_ctrl_k_saves_a_key() {
        let (chat, dir) = super::motion_tests::chat_in_dir();
        let mut chat = chat.with_reduced_motion(true);
        chat.key(super::Key::F(1), super::Mods::default());
        assert_eq!(chat.pick, super::Pick::Help);
        let labels: Vec<String> = chat
            .picker
            .matches()
            .iter()
            .map(|item| item.label.clone())
            .collect();
        assert!(labels.iter().any(|l| l.starts_with("Rewind")), "{labels:?}");
        assert!(
            labels.iter().any(|l| l.contains("✎ files")),
            "symbols explained"
        );
        chat.key(super::Key::Esc, super::Mods::default());
        // ctrl+k: the key field, shown as dots, saved to Mycelium state.
        let ctrl = super::Mods {
            ctrl: true,
            ..super::Mods::default()
        };
        chat.key(super::Key::Char('k'), ctrl);
        assert_eq!(chat.pick, super::Pick::Key);
        let name = chat.entering_key.clone().expect("a variable to set");
        chat.paste("sk-test-123");
        let popup = chat.frame(80, 24).popup.expect("the field is open");
        let field = popup.field.expect("a text field").0;
        assert!(!field.contains("sk-test"), "never shown: {field}");
        chat.key(super::Key::Enter, super::Mods::default());
        let keys = super::keys_map(&chat.app);
        assert_eq!(keys.get(&name).map(String::as_str), Some("sk-test-123"));
        assert!(!dir.join("keys.env").exists(), "no legacy keys file");
        assert_eq!(std::env::var(&name).unwrap(), "sk-test-123");
        // SAFETY: test-only, this variable is not read elsewhere.
        unsafe { std::env::remove_var(&name) };
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn files_changed_line_and_plain_words() {
        let line = super::changes_line(&[
            "src/a.rs".into(),
            "src/b.rs".into(),
            "c".into(),
            "d".into(),
            "e".into(),
        ]);
        assert_eq!(
            line,
            "✎ 5 files changed\tsrc/a.rs, src/b.rs, c, d +1 more\n"
        );
        let lines = crate::answer_lines(&line);
        let laid = crate::layout::turn_rows(&lines, 80, None, crate::layout::Fold::all(), false);
        let text: String = laid.rows[0].iter().map(|run| run.text.as_str()).collect();
        assert!(text.starts_with("✎ 5 files changed · src/a.rs"), "{text}");
        assert!(
            super::history(&[line.trim_end().to_string()]).is_empty(),
            "never sent to the model"
        );
        // An image a program read stays with its run; one row per step.
        let body = "⏵ Look\t1 call · 0.1s\n⎿ ✓\tread\tshot.png\t\n▣ [Image #1] shot.png\t/tmp/x.png\n✻ thinking more\n⏵ Again\t1 call · 0.1s\n⎿ ✓\tread\tb\t\nanswer\n";
        let lines = crate::answer_lines(body);
        let laid =
            crate::layout::turn_rows(&lines, 80, None, crate::layout::Fold::default(), false);
        let summaries = laid
            .rows
            .iter()
            .filter(|row| row.get(1).is_some_and(|run| run.text == "▸ "))
            .count();
        assert_eq!(summaries, 3, "a row per step: two programs, one reasoning");
    }

    #[test]
    fn history_is_this_session() {
        let body: Vec<String> = format!(
            "{}{}\n{}",
            crate::user_turn("hi"),
            super::serialize(&sample()),
            crate::user_turn("next")
        )
        .lines()
        .map(String::from)
        .collect();
        let messages = history(&body);
        let roles: Vec<shroom_harness::ai::Role> =
            messages.iter().map(|message| message.role).collect();
        use shroom_harness::ai::Role::*;
        assert_eq!(roles, [User, Assistant, User]);
        assert_eq!(
            messages[1].text(),
            "Resolver is **3**.",
            "tool logs are not replayed as text"
        );
        assert!(
            matches!(&messages[1].content[0], shroom_harness::ai::Content::Thinking { text, .. } if text.contains("then answer"))
        );
        assert_eq!(messages[2].text(), "next");
    }

    #[test]
    fn hints_name_their_keys() {
        let ctrl = Mods {
            ctrl: true,
            ..Mods::default()
        };
        assert_eq!(binding("ctrl+p sessions"), Some((Key::Char('p'), ctrl)));
        assert_eq!(binding("esc close"), Some((Key::Esc, Mods::default())));
        assert_eq!(binding("↑ older"), Some((Key::PageUp, Mods::default())));
        for text in [
            "type to filter",
            "click copy",
            "↑/↓ move",
            "✓ copied 3 lines",
            "generating…",
        ] {
            assert_eq!(binding(text), None, "{text}");
        }
    }
}

/// Every state change animates: driven through the real `Chat::frame` on a
/// fake clock, the way both clients call it.
#[cfg(test)]
mod motion_tests {
    use std::time::{Duration, Instant};

    use std::sync::Arc;

    use super::{Chat, Frame, Hosts, Key, Mods, Slot, intern, plugin_ctx, plugin_reply};
    use crate::NIGHT;
    use shroom_core::Action;

    const COLS: usize = 60;
    const ROWS: usize = 16;
    const FRAME: Duration = Duration::from_millis(16);

    /// The rows on screen, as text.
    fn rows_at(chat: &mut Chat, at: Instant) -> Vec<String> {
        chat.frame_at(COLS, ROWS, at)
            .rows
            .iter()
            .map(|row| row.iter().map(|run| run.text.as_str()).collect())
            .collect()
    }

    /// Rows of a step's body: the ones on its gutter, under its header.
    fn body_rows(rows: &[String]) -> usize {
        rows.iter().filter(|row| row.contains('│')).count()
    }

    /// The row of the step headed `title`, on screen now.
    fn step_row(chat: &mut Chat, at: Instant, title: &str) -> usize {
        let rows = rows_at(chat, at);
        rows.iter()
            .position(|row| row.contains(title))
            .unwrap_or_else(|| panic!("no step {title}: {rows:#?}"))
    }

    #[test]
    fn a_clicked_step_unrolls_and_rolls_up() {
        let body = format!(
            "{}{}",
            crate::user_turn("which resolver?"),
            super::serialize(&super::tests::sample())
        );
        let (mut chat, dir) = chat_in_dir();
        chat = chat.with_mouse();
        chat.dispatch(shroom_core::Action::Append(body));
        let t0 = Instant::now();
        let four = body_rows(&rows_at(&mut chat, t0).clone()).max(4);
        assert_eq!(body_rows(&rows_at(&mut chat, t0)), 0, "folded at rest");
        let at = step_row(&mut chat, t0, "read config");
        chat.click(at, 4, 1, Mods::default());
        assert!(chat.animating(), "the click starts an animation");
        let open: Vec<usize> = (0..20)
            .map(|n| body_rows(&rows_at(&mut chat, t0 + n * FRAME)))
            .collect();
        assert!(open.windows(2).all(|pair| pair[1] >= pair[0]), "{open:?}");
        assert_eq!(open[19], four, "open by the end: {open:?}");
        assert!(open[3] < four, "a row at a time, not at once: {open:?}");
        // A click on the header folds it back, as slowly.
        let at = step_row(&mut chat, t0 + 20 * FRAME, "read config");
        chat.click(at, 4, 1, Mods::default());
        assert!(chat.animating(), "folding animates too");
        let shut: Vec<usize> = (0..20)
            .map(|n| body_rows(&rows_at(&mut chat, t0 + (21 + n) * FRAME)))
            .collect();
        assert!(shut.windows(2).all(|pair| pair[1] <= pair[0]), "{shut:?}");
        assert_eq!(shut[19], 0, "gone by the end: {shut:?}");
        assert!(shut[3] > 0, "a row at a time, not at once: {shut:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_step_of_the_turn_in_flight_folds_the_same_way() {
        let (mut chat, dir) = chat_in_dir();
        chat = chat.with_mouse();
        // The answer in flight: its done work folds into steps like any
        // other, so a click on one must animate what the stored turns do.
        chat.live_doc = Some(chat.viewed_doc());
        chat.clock.start();
        // The answer under way is the last block; the work before it folds.
        chat.live.extend(super::tests::sample());
        let t0 = Instant::now();
        let at = step_row(&mut chat, t0, "read config");
        assert_eq!(body_rows(&rows_at(&mut chat, t0)), 0, "folded at rest");
        chat.click(at, 4, 1, Mods::default());
        assert!(chat.animating(), "the turn in flight animates too");
        let open: Vec<usize> = (0..20)
            .map(|n| body_rows(&rows_at(&mut chat, t0 + n * FRAME)))
            .collect();
        assert!(open[3] > 0 && open[19] > open[3], "it unrolls: {open:?}");
        let at = step_row(&mut chat, t0 + 20 * FRAME, "read config");
        chat.click(at, 4, 1, Mods::default());
        let shut: Vec<usize> = (0..20)
            .map(|n| body_rows(&rows_at(&mut chat, t0 + (21 + n) * FRAME)))
            .collect();
        assert_eq!(shut[19], 0, "and rolls up: {shut:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    fn chat() -> (Chat, std::path::PathBuf) {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("shroom-motion-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        (Chat::open_in(dir.clone()).with_reduced_motion(false), dir)
    }

    /// A fresh chat in its own data dir, for other test modules.
    pub(super) fn chat_in_dir() -> (Chat, std::path::PathBuf) {
        chat()
    }

    #[test]
    fn selection_colours_and_icon_fill_glide_both_ways() {
        // A drawer item or toggle's selection: colours and the icon's fill
        // (outlined to filled) move on the default effects spring, not cut.
        use crate::motion::ControlSpec;
        let (mut chat, dir) = chat();
        let t0 = Instant::now();
        let off = ControlSpec::default();
        let on = ControlSpec {
            checked: true,
            ..off
        };
        chat.frame_at(COLS, ROWS, t0);
        assert_eq!(chat.control_look(9, off).checked, 0.0);
        let mut run = |spec: ControlSpec, from: u32| {
            let mut seen = Vec::new();
            for n in from..from + 24 {
                chat.frame_at(COLS, ROWS, t0 + n * FRAME);
                seen.push(chat.control_look(9, spec).checked);
            }
            seen
        };
        let fill = run(on, 1);
        assert!(fill[0] < 0.5, "a glide, not a cut: {fill:?}");
        assert!(fill.windows(2).all(|p| p[1] >= p[0]), "{fill:?}");
        assert!(fill[7] >= 0.9, "90 % within 120 ms: {fill:?}");
        assert_eq!(fill[19], 1.0, "at rest by 320 ms: {fill:?}");
        let clear = run(off, 30);
        assert!(clear[0] > 0.5, "{clear:?}");
        assert!(clear.windows(2).all(|p| p[1] <= p[0]), "{clear:?}");
        assert_eq!(clear[19], 0.0, "{clear:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_text_field_floats_its_label_and_fades_its_placeholder_on_focus() {
        // Compose's TextFieldImpl transition: focusing an empty field floats
        // the label (fast spatial), turns label and indicator to the focus
        // colour (fast effects), thickens the indicator (fast spatial) and
        // fades the placeholder in (slow effects in Compose; default
        // effects here, see Controls::field). Blurring with text keeps the
        // label up and hides the placeholder; emptying rests the label.
        use crate::motion::FieldSpec;
        let (mut chat, dir) = chat();
        let t0 = Instant::now();
        let rest = FieldSpec::default();
        let focused = FieldSpec {
            focused: true,
            populated: false,
        };
        chat.frame_at(COLS, ROWS, t0);
        let first = chat.field_look(4, rest);
        assert_eq!(
            (first.label, first.focus, first.indicator, first.placeholder),
            (0.0, 0.0, 0.0, 0.0),
            "starts at rest, not animating in"
        );
        let mut run = |spec: FieldSpec, from: u32| {
            (from..from + 26)
                .map(|n| {
                    chat.frame_at(COLS, ROWS, t0 + n * FRAME);
                    chat.field_look(4, spec)
                })
                .collect::<Vec<_>>()
        };
        let on = run(focused, 1);
        let label: Vec<f32> = on.iter().map(|look| look.label).collect();
        let focus: Vec<f32> = on.iter().map(|look| look.focus).collect();
        let shown: Vec<f32> = on.iter().map(|look| look.placeholder).collect();
        let thick: Vec<f32> = on.iter().map(|look| look.indicator).collect();
        assert!(label[0] < 0.5, "a float, not a jump: {label:?}");
        assert!(label[7] >= 0.9, "90 % within 120 ms: {label:?}");
        assert!(
            label.iter().all(|v| *v <= 1.1),
            "fast spatial overshoots a little: {label:?}"
        );
        // Fast spatial rests within 400 ms (motion.rs holds it to that).
        assert_eq!(label[24], 1.0, "at rest by 400 ms: {label:?}");
        assert_eq!(thick[24], 1.0, "{thick:?}");
        for seen in [&focus, &shown] {
            assert!(seen[0] < 0.5, "{seen:?}");
            assert!(seen.windows(2).all(|p| p[1] >= p[0]), "{seen:?}");
            assert!(seen[7] >= 0.9, "{seen:?}");
            assert_eq!(seen[19], 1.0, "{seen:?}");
        }
        // Blurred with text: label stays floated, colours and placeholder go.
        let typed = FieldSpec {
            focused: false,
            populated: true,
        };
        let off = run(typed, 30);
        assert!(off.iter().all(|look| look.label == 1.0), "{off:?}");
        let focus: Vec<f32> = off.iter().map(|look| look.focus).collect();
        let shown: Vec<f32> = off.iter().map(|look| look.placeholder).collect();
        for seen in [&focus, &shown] {
            assert!(seen[0] > 0.5, "{seen:?}");
            assert!(seen.windows(2).all(|p| p[1] <= p[0]), "{seen:?}");
            assert_eq!(seen[19], 0.0, "{seen:?}");
        }
        // Emptied while blurred: the label comes back down into the field.
        let down = run(rest, 70);
        assert!(down[0].label > 0.5, "{down:?}");
        assert!(down[7].label <= 0.1, "{down:?}");
        assert_eq!(down[24].label, 0.0, "{down:?}");
        assert!(down.iter().all(|look| look.placeholder == 0.0));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_button_press_ripples_morphs_and_fades_on_the_spec_clock() {
        use crate::motion::{ControlEvent, ControlSpec};
        let (mut chat, dir) = chat();
        let t0 = Instant::now();
        let spec = ControlSpec {
            elevation: [1.0, 2.0, 1.0, 1.0],
            ..ControlSpec::default()
        };
        chat.frame_at(COLS, ROWS, t0);
        let rest = chat.control_look(7, spec);
        assert_eq!(
            (rest.hovered, rest.pressed, rest.elevation),
            (0.0, 0.0, 1.0)
        );
        assert!(rest.ripples.is_empty());

        // Hover: the state layer fades in on the effects spring (90 % in
        // under 120 ms, no bounce); the lift takes 120 ms.
        chat.control(7, ControlEvent::Hover(true));
        chat.frame_at(COLS, ROWS, t0 + FRAME);
        chat.control_look(7, spec);
        let mut fade = Vec::new();
        for n in 2..=20 {
            chat.frame_at(COLS, ROWS, t0 + n * FRAME);
            let look = chat.control_look(7, spec);
            fade.push(look.hovered);
            if n == 2 {
                assert!(look.elevation > 1.0 && look.elevation < 2.0);
            }
        }
        assert!(
            fade[0] > 0.0 && fade[0] < 0.5,
            "a fade, not a cut: {fade:?}"
        );
        assert!(fade.windows(2).all(|p| p[1] >= p[0]), "{fade:?}");
        assert!(fade[6] >= 0.9, "90 % by 128 ms: {fade:?}");
        assert_eq!(fade[18], 1.0, "at rest by 320 ms: {fade:?}");
        let hovered = chat.control_look(7, spec);
        assert_eq!(hovered.elevation, 2.0);

        // Press at the left edge: a ripple from there, the shape on its way.
        chat.control(
            7,
            ControlEvent::Press {
                at: (4.0, 20.0),
                size: (120.0, 40.0),
            },
        );
        let pressed_at = t0 + 11 * FRAME;
        chat.frame_at(COLS, ROWS, pressed_at);
        let first = chat.control_look(7, spec);
        assert_eq!(first.ripples.len(), 1);
        assert_eq!(first.ripples[0].at, (4.0, 20.0));
        assert_eq!(first.ripples[0].alpha, 0.0, "starts invisible");
        chat.frame_at(COLS, ROWS, pressed_at + FRAME * 2);
        let mid = chat.control_look(7, spec);
        assert!(mid.pressed > 0.0 && mid.pressed < 1.0, "{}", mid.pressed);
        let ripple = mid.ripples[0];
        assert!(ripple.alpha > 0.3 && ripple.alpha < 0.6, "{}", ripple.alpha);
        assert!(ripple.grow > 0.0 && ripple.grow < 1.0);

        // A quick release: the ripple still grows fully, then fades out.
        chat.control(7, ControlEvent::Release);
        assert!(chat.animating(), "a released ripple keeps frames coming");
        let mut t = pressed_at + FRAME * 2;
        let mut last = ripple.alpha;
        for _ in 0..12 {
            t += FRAME;
            chat.frame_at(COLS, ROWS, t);
            let look = chat.control_look(7, spec);
            if let Some(r) = look.ripples.first()
                && r.grow < 1.0
            {
                assert!(r.alpha >= last, "no fade before fully grown");
                last = r.alpha;
            }
        }
        for _ in 0..12 {
            t += FRAME;
            chat.frame_at(COLS, ROWS, t);
            chat.control_look(7, spec);
        }
        let done = chat.control_look(7, spec);
        assert!(done.ripples.is_empty(), "the ripple is gone");
        assert!(!chat.animating(), "and nothing keeps frames coming");
        assert_eq!(done.pressed, 0.0, "back to the resting shape");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn expressive_shapes_morph_on_fast_spatial_and_keep_momentum() {
        use crate::motion::{ControlEvent, ControlSpec, Corners, Shapes, Spring};
        let (mut chat, dir) = chat();
        let t0 = Instant::now();
        // A list item's: 4 at rest, 12 hovered, 16 pressed (Compose).
        let spec = ControlSpec {
            shape: Spring::FAST_SPATIAL,
            shapes: Some(Shapes {
                hovered: Corners::all(12.0),
                focused: Corners::all(16.0),
                pressed: Corners::all(16.0),
                checked: Corners::all(16.0),
                ..Shapes::fixed(Corners::new(16.0, 4.0))
            }),
            ..ControlSpec::default()
        };
        chat.frame_at(COLS, ROWS, t0);
        assert_eq!(chat.control_look(5, spec).corners, Corners::new(16.0, 4.0));
        chat.control(5, ControlEvent::Hover(true));
        let mut tops = Vec::new();
        let mut bottoms = Vec::new();
        for n in 1..=40 {
            chat.frame_at(COLS, ROWS, t0 + n * FRAME);
            let look = chat.control_look(5, spec);
            tops.push(look.corners.top);
            bottoms.push(look.corners.bottom);
        }
        // Each side springs to its own target: the top moves in, the bottom
        // out, past 12 by fast spatial's overshoot, then settles.
        assert!(bottoms[1] > 4.0 && bottoms[1] < 12.0, "{bottoms:?}");
        let over = bottoms.iter().cloned().fold(0.0, f32::max);
        assert!(over > 12.3 && over < 13.2, "overshoot {over}");
        assert!(tops.iter().cloned().fold(16.0, f32::min) < 11.9);
        assert!(bottoms[7] > 4.0 + 0.9 * 8.0, "90 % in 120 ms: {bottoms:?}");
        assert_eq!(bottoms.last(), Some(&12.0));
        assert_eq!(tops.last(), Some(&12.0));
        // Pressed wins over hovered; the release springs back from where it is.
        chat.control(
            5,
            ControlEvent::Press {
                at: (1.0, 1.0),
                size: (100.0, 56.0),
            },
        );
        let t1 = t0 + 41 * FRAME;
        chat.frame_at(COLS, ROWS, t1);
        chat.control_look(5, spec);
        chat.frame_at(COLS, ROWS, t1 + 2 * FRAME);
        let mid = chat.control_look(5, spec).corners.bottom;
        assert!(mid > 12.0 && mid < 16.0, "{mid}");
        chat.control(5, ControlEvent::Release);
        chat.frame_at(COLS, ROWS, t1 + 3 * FRAME);
        let turned = chat.control_look(5, spec).corners.bottom;
        assert!(turned > mid, "keeps its momentum: {mid} → {turned}");
        chat.control(5, ControlEvent::Hover(false));
        for n in 4..=40 {
            chat.frame_at(COLS, ROWS, t1 + n * FRAME);
            chat.control_look(5, spec);
        }
        assert_eq!(chat.control_look(5, spec).corners, Corners::new(16.0, 4.0));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn keyboard_focus_rings_grow_then_settle() {
        use crate::motion::{ControlSpec, RING_ACTIVE, RING_WIDTH};
        let (mut chat, dir) = chat();
        let t0 = Instant::now();
        let mut spec = ControlSpec::default();
        chat.frame_at(COLS, ROWS, t0);
        assert_eq!(chat.control_look(3, spec).ring, None);
        spec.focused = true;
        assert_eq!(chat.control_look(3, spec).ring, Some(0.0));
        let ring_at = |chat: &mut Chat, ms: u64| {
            chat.frame_at(COLS, ROWS, t0 + Duration::from_millis(ms));
            chat.control_look(3, spec).ring.unwrap()
        };
        let mut peak = 0.0f32;
        let mut ms = 0;
        while ms < 700 {
            ms += 16;
            peak = peak.max(ring_at(&mut chat, ms));
        }
        assert!((peak - RING_ACTIVE).abs() < 0.5, "peak {peak}");
        assert_eq!(ring_at(&mut chat, ms + 16), RING_WIDTH);
        spec.focused = false;
        assert_eq!(chat.control_look(3, spec).ring, None);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Body of an answer with `n` numbered lines.
    fn lines(n: usize) -> String {
        (0..n).map(|i| format!("line {i}\n\n")).collect()
    }

    fn text(frame: &Frame) -> Vec<String> {
        frame
            .rows
            .iter()
            .map(|row| row.iter().map(|run| run.text.as_str()).collect())
            .collect()
    }

    /// A plugin's card can hold a line with breaks in it (a goal written
    /// over several): each of them is a row of the card, drawn in its box.
    #[test]
    fn a_card_line_with_breaks_in_it_is_drawn_as_rows() {
        let (mut chat, dir) = chat();
        chat.dialog = Some(shroom_core::Dialog {
            title: "goal".into(),
            lines: vec!["Cleared: one\ntwo\r\nthree\n".into()],
            send: None,
        });
        let mut t = Instant::now();
        // A card fades in: settle the animation before reading its rows.
        let frames = settle(&mut chat, &mut t, 40);
        let popup = frames
            .last()
            .and_then(|frame| frame.popup.clone())
            .expect("the card is drawn");
        let rows: Vec<String> = popup
            .rows
            .iter()
            .map(|row| row.iter().map(|run| run.text.as_str()).collect())
            .collect();
        let joined = rows.join("\n");
        let one = rows
            .iter()
            .position(|row| row.contains("Cleared: one"))
            .unwrap_or_else(|| panic!("the first row is drawn:\n{joined}"));
        let three = rows
            .iter()
            .position(|row| row.contains("three"))
            .unwrap_or_else(|| panic!("the last row is drawn:\n{joined}"));
        assert!(three > one, "one row a line:\n{joined}");
        assert!(
            !rows.iter().any(|row| row.contains('\n')),
            "no row holds a break:\n{joined}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Frames until nothing moves; returns them all.
    fn settle(chat: &mut Chat, t: &mut Instant, max: usize) -> Vec<Frame> {
        let mut frames = Vec::new();
        for _ in 0..max {
            *t += FRAME;
            frames.push(chat.frame_at(COLS, ROWS, *t));
            if !chat.motions.active() {
                return frames;
            }
        }
        panic!("still moving after {max} frames");
    }

    fn row_with<'a>(frame: &'a Frame, needle: &str) -> Option<&'a crate::layout::Row> {
        frame.rows.iter().find(|row| {
            row.iter()
                .map(|run| run.text.as_str())
                .collect::<String>()
                .contains(needle)
        })
    }

    #[test]
    fn the_program_shows_while_it_is_written_then_runs_in_place() {
        use shroom_harness::engine::Update;
        let (mut chat, dir) = chat();
        chat.apply(Update::Drafting {
            title: None,
            lines: 1,
        });
        chat.apply(Update::Drafting {
            title: Some("read config".into()),
            lines: 3,
        });
        assert_eq!(chat.live.len(), 1, "one row, updated in place");
        assert!(chat.drafting());
        chat.apply(Update::Program {
            title: "read config".into(),
        });
        assert_eq!(chat.live.len(), 1, "the draft becomes the program");
        assert!(!chat.drafting());
        chat.apply(Update::Compacting);
        chat.apply(Update::Call(shroom_harness::js::Call {
            id: 0,
            running: true,
            verb: "sh".into(),
            target: "ls".into(),
            info: String::new(),
            ok: true,
            output: String::new(),
        }));
        let super::Segment::Program { calls, .. } = &chat.live[0] else {
            panic!("program first");
        };
        assert_eq!(
            calls.len(),
            1,
            "calls skip the note and land on the program"
        );
        // A retry drops a half-written draft with the rest of the attempt.
        chat.apply(Update::Drafting {
            title: None,
            lines: 2,
        });
        chat.apply(Update::Attempt);
        assert!(!chat.drafting());
        let _ = std::fs::remove_dir_all(dir);
    }

    fn agent(id: &str, status: shroom_harness::engine::agents::Status) -> super::AgentInfo {
        super::AgentInfo {
            id: id.into(),
            title: format!("Title of {id}"),
            task: format!("task of {id}"),
            status,
            report: String::new(),
            turns: 0,
            cost: 0.0,
            model: "m".into(),
            write: false,
            worktree: None,
            isolated: false,
        }
    }

    fn call(id: usize, running: bool) -> shroom_harness::engine::Update {
        shroom_harness::engine::Update::Call(shroom_harness::js::Call {
            id,
            running,
            verb: "sh".into(),
            target: format!("step {id}"),
            info: if running { String::new() } else { "ok".into() },
            ok: true,
            output: String::new(),
        })
    }

    #[test]
    fn subagents_live_in_a_fixed_dock_that_never_moves_the_transcript() {
        use shroom_harness::engine::agents::{Event, Status};
        let (mut chat, dir) = chat();
        chat.dispatch(Action::Append(lines(40)));
        let doc = chat.client.app().selected().unwrap().id;
        let scope = doc.to_string();
        let changed = |id: &str, status| Event::Changed {
            scope: scope.clone(),
            info: agent(id, status),
            cost: 0.0,
        };
        let mut t = Instant::now();
        chat.frame_at(COLS, ROWS, t);
        settle(&mut chat, &mut t, 60);
        chat.agent_event(changed("a1", Status::Running));
        chat.agent_event(changed("a2", Status::Running));
        let frames = settle(&mut chat, &mut t, 60);
        let docked = frames.last().unwrap();
        let dock_rows = ROWS - 3 - docked.viewport - 1;
        assert_eq!(dock_rows, 5, "air + two agents, two rows each");
        let transcript = text(docked)[..docked.viewport].to_vec();
        let dock = text(docked)[docked.viewport + 1..docked.viewport + 5].to_vec();
        assert!(dock[0].starts_with("◆ Title of a1"), "{dock:?}");
        assert!(dock[0].trim_end().ends_with("a1 · 0s"), "{dock:?}");
        assert!(
            dock[1].starts_with("│ starting"),
            "activity on the rail: {dock:?}"
        );
        assert!(
            dock.iter().all(|row| row.trim() != "│"),
            "no empty rail rows: {dock:?}"
        );

        // Dozens of calls: the dock keeps its height, the transcript stands still.
        for step in 0..30 {
            for id in ["a1", "a2"] {
                for running in [true, false] {
                    chat.agent_event(Event::Update {
                        scope: scope.clone(),
                        id: id.into(),
                        update: call(step, running),
                    });
                }
            }
            t += FRAME;
            let frame = chat.frame_at(COLS, ROWS, t);
            let rows = text(&frame);
            assert_eq!(frame.viewport, docked.viewport, "step {step}: height fixed");
            assert_eq!(rows[..frame.viewport], transcript[..], "step {step}: still");
            let newest = format!("step {step}");
            assert!(rows[frame.viewport + 2].contains(&newest), "{rows:?}");
        }

        // One finishes: it leaves the dock (gliding) and gets a row in the chat.
        chat.agent_event(changed("a1", Status::Idle));
        let frames = settle(&mut chat, &mut t, 60);
        let after = frames.last().unwrap();
        assert_eq!(ROWS - 3 - after.viewport - 1, 3, "air + one agent left");
        let all = text(after).join("\n");
        assert!(
            all.contains("▸ Title of a1") && all.contains("1 agent"),
            "folded once done: {all}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn plugin_functions_answer_through_one_host() {
        struct One(&'static str);
        impl shroom_harness::js::Host for One {
            fn names(&self) -> &[&'static str] {
                std::slice::from_ref(&self.0)
            }
            fn call<'a>(
                &'a self,
                name: &'a str,
                _args: Vec<serde_json::Value>,
            ) -> shroom_harness::js::HostFuture<'a> {
                Box::pin(async move { Ok((serde_json::json!(self.0), name.to_string())) })
            }
        }
        let hosts = Hosts::new(vec![
            Arc::new(One("agents.run")),
            Arc::new(One("tasks.list")),
            Arc::new(One("agents.run")),
        ]);
        assert_eq!(
            shroom_harness::js::Host::names(&hosts),
            ["agents.run", "tasks.list"]
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let reply = runtime.block_on(shroom_harness::js::Host::call(&hosts, "tasks.list", vec![]));
        assert_eq!(
            reply,
            Ok((serde_json::json!("tasks.list"), "tasks.list".into()))
        );
        assert!(
            runtime
                .block_on(shroom_harness::js::Host::call(&hosts, "nope", vec![]))
                .is_err()
        );
        assert!(std::ptr::eq(intern("tasks.x"), intern("tasks.x")));

        assert_eq!(
            plugin_reply("t", br#"{"ok":[1,2],"text":"2 tasks"}"#),
            Ok((serde_json::json!([1, 2]), "2 tasks".into()))
        );
        assert_eq!(
            plugin_reply("t", br#"{"error":"no task #9"}"#),
            Err("no task #9".into())
        );
        assert!(plugin_reply("t", b"garbage").is_err());
        let ctx: serde_json::Value =
            serde_json::from_str(&plugin_ctx("p#1", Default::default())).unwrap();
        assert_eq!(ctx["session"], "p#1");
        assert!(ctx["now"].as_u64().unwrap() > 0);
    }

    #[test]
    fn each_session_keeps_its_model_and_thinking() {
        use shroom_harness::ai::Effort;
        let (mut chat, dir) = chat();
        let a = chat.client.app().selected().unwrap().id;
        // A session with a turn: empty ones are tidied away on restart.
        chat.dispatch(Action::Append("❯ hi\nhello\n".into()));
        chat.settings.model = "anthropic/claude-opus".into();
        chat.settings.effort = Some(Effort::Max);
        chat.remember_model();
        chat.dispatch(Action::New);
        let b = chat.client.app().selected().unwrap().id;
        assert_eq!(
            chat.settings.model, "anthropic/claude-opus",
            "a new session keeps the pick"
        );
        chat.settings.model = "deepseek/deepseek-flash".into();
        chat.settings.effort = Some(Effort::Low);
        chat.remember_model();
        chat.dispatch(Action::Select(a));
        assert_eq!(chat.settings.model, "anthropic/claude-opus");
        assert_eq!(chat.settings.effort, Some(Effort::Max));
        chat.dispatch(Action::Select(b));
        assert_eq!(chat.settings.effort, Some(Effort::Low));
        drop(chat);
        // A restart onto session a brings its pick back.
        let reopened = Chat::open_in(dir.clone()).session(a);
        assert_eq!(reopened.settings.model, "anthropic/claude-opus");
        assert_eq!(reopened.settings.effort, Some(Effort::Max));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn queued_file_writes_land_on_switch_close_and_delete() {
        let (mut chat, dir) = chat();
        let a = chat.client.app().selected().unwrap().id;
        chat.dispatch(Action::Append("❯ hi\nhello\n".into()));
        chat.settings.model = "anthropic/claude-opus".into();
        chat.save_session_model(a);
        // The pick is queued; switching sessions flushes it first.
        chat.dispatch(Action::New);
        assert!(
            chat.store.read(a, Slot::Model).is_some(),
            "the pick landed before the switch"
        );

        // Removing a session's files can be slow: it is queued, and a flush
        // waits for it.
        let b = chat.client.app().selected().unwrap().id;
        chat.save_session_model(b);
        chat.flush_writes();
        assert!(chat.store.read(b, Slot::Model).is_some());
        let agents = chat.project.join("agents").join(b.to_string());
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(agents.join("agent.log"), "x").unwrap();
        chat.delete_session(b);
        assert!(
            chat.store.read(b, Slot::Model).is_none(),
            "deleted session's pick is gone"
        );
        assert!(!agents.exists(), "deleted session's files are gone");

        // A queued write still lands when the chat is dropped (quit).
        let c = chat.client.app().selected().unwrap().id;
        chat.save_session_model(c);
        drop(chat);
        let reopened = Chat::open_in(dir.clone());
        assert!(
            reopened.store.read(c, Slot::Model).is_some(),
            "drop flushed the queue"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn exact_conversations_survive_a_restart() {
        use shroom_harness::ai::{Content, Message};
        let (chat, dir) = chat();
        let doc = chat.client.app().selected().unwrap().id;
        let exact = vec![
            Message::user("go"),
            Message::assistant(vec![Content::ToolCall {
                id: "c1".into(),
                name: "js".into(),
                arguments: serde_json::json!({"title": "List", "code": "return 1"}),
                thought_signatures: Vec::new(),
            }]),
            Message::tool("c1", "1"),
            Message::assistant(vec![Content::Text {
                text: "done".into(),
            }]),
        ];
        chat.save_conversation(doc, &exact);
        drop(chat);
        let reopened = Chat::open_in(dir.clone());
        assert_eq!(
            reopened.load_conversation(doc),
            Some(exact),
            "tool calls and results kept"
        );
        assert_eq!(reopened.load_conversation(doc + 99), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn reading_a_session_does_not_wait_for_another_sessions_save() {
        use shroom_harness::ai::Message;
        use shroom_harness::engine::store::{Memory, Store};

        /// Holds writes until opened, standing in for a disk under load.
        struct Gated {
            inner: Arc<Memory>,
            open: std::sync::Mutex<bool>,
            cv: std::sync::Condvar,
        }
        impl Store for Gated {
            fn read(&self, doc: super::DocId, slot: super::Slot) -> Option<String> {
                self.inner.read(doc, slot)
            }
            fn write(&self, doc: super::DocId, slot: super::Slot, text: &str) {
                let mut open = self.open.lock().unwrap();
                while !*open {
                    open = self.cv.wait(open).unwrap();
                }
                drop(open);
                self.inner.write(doc, slot, text);
            }
            fn remove(&self, doc: super::DocId, slot: super::Slot) {
                self.inner.remove(doc, slot);
            }
            fn docs(&self, slot: super::Slot) -> Vec<super::DocId> {
                self.inner.docs(slot)
            }
        }

        let (_, dir) = chat();
        let store = Arc::new(Gated {
            inner: Memory::new(),
            open: std::sync::Mutex::new(false),
            cv: std::sync::Condvar::new(),
        });
        let chat = Chat::open_with_store(dir.clone(), dir.clone(), store.clone());
        let doc = chat.client.app().selected().unwrap().id;
        chat.save_conversation(doc, &[Message::user("kept")]);
        let release = store.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(600));
            *release.open.lock().unwrap() = true;
            release.cv.notify_all();
        });
        std::thread::sleep(std::time::Duration::from_millis(50));

        // Another session's read must not wait for doc's blocked write.
        let started = Instant::now();
        assert_eq!(chat.load_conversation(doc + 99), None);
        assert!(
            started.elapsed() < std::time::Duration::from_millis(300),
            "waited on another session's write: {:?}",
            started.elapsed()
        );
        // Its own read still waits for and sees its pending write.
        assert_eq!(
            chat.load_conversation(doc).map(|m| m[0].text()),
            Some("kept".into())
        );
        drop(chat);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn sessions_survive_a_restart_in_any_store() {
        use shroom_harness::ai::Message;
        let (_, dir) = chat();
        let store = shroom_harness::engine::store::Memory::new();
        let chat = Chat::open_with_store(dir.clone(), dir.clone(), store.clone());
        let doc = chat.client.app().selected().unwrap().id;
        chat.save_conversation(doc, &[Message::user("kept elsewhere")]);
        drop(chat);

        // A new app over the same store finds it, and the files never saw it.
        let reopened = Chat::open_with_store(dir.clone(), dir.clone(), store);
        assert_eq!(
            reopened.load_conversation(doc).map(|m| m[0].text()),
            Some("kept elsewhere".into())
        );
        assert!(
            !dir.join("conversations")
                .join(format!("{doc}.json"))
                .exists()
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn scrollbars_stay_collapsed_until_hovered() {
        let (mut chat, dir) = chat();
        chat.dispatch(Action::Append(lines(60)));
        let mut t = Instant::now();
        chat.frame_at(COLS, ROWS, t);
        settle(&mut chat, &mut t, 60);
        let open = |chat: &mut Chat, t: Instant| {
            let frame = chat.frame_at(COLS, ROWS, t);
            frame
                .bars
                .iter()
                .find(|bar| bar.id == crate::layout::TRANSCRIPT_BAR)
                .unwrap()
                .openness()
        };
        assert_eq!(open(&mut chat, t), 0.0, "collapsed at rest");
        assert!(chat.hover_bar(crate::layout::TRANSCRIPT_BAR, true));
        assert!(
            !chat.hover_bar(crate::layout::TRANSCRIPT_BAR, true),
            "no change, no redraw"
        );
        t += FRAME;
        let first = open(&mut chat, t);
        assert!(first < 0.5, "it springs open, not jumps: {first}");
        settle(&mut chat, &mut t, 60);
        assert_eq!(open(&mut chat, t), 1.0, "expanded while hovered");
        chat.hover_bar(crate::layout::TRANSCRIPT_BAR, false);
        settle(&mut chat, &mut t, 60);
        assert_eq!(open(&mut chat, t), 0.0, "collapses again");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn idle_screen_does_not_animate() {
        let (mut chat, dir) = chat();
        let mut t = Instant::now();
        chat.frame_at(COLS, ROWS, t);
        for _ in 0..5 {
            t += FRAME;
            chat.frame_at(COLS, ROWS, t);
        }
        assert!(!chat.animating(), "nothing changed, nothing moves");
        assert_eq!(chat.frame_interval(), crate::motion::SLOW);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn new_rows_fade_in_quickly() {
        let (mut chat, dir) = chat();
        let mut t = Instant::now();
        chat.frame_at(COLS, ROWS, t);
        chat.dispatch(Action::Append("fresh answer\n".into()));
        t += FRAME;
        let first = chat.frame_at(COLS, ROWS, t);
        let paint = row_with(&first, "fresh answer").expect("row shown at once")[0].paint;
        assert_eq!(paint.fg, NIGHT.bg, "starts invisible: {paint:?}");
        assert!(chat.animating());
        assert_eq!(chat.frame_interval(), crate::motion::FAST);
        // zeron's fade-in: 500 ms on an expo-out curve, so 90 % visible
        // in about the first 130 ms.
        let frames = settle(&mut chat, &mut t, 60);
        assert!(
            frames.len() * 16 <= 520,
            "settles in {} ms",
            frames.len() * 16
        );
        let colours: Vec<u32> = frames
            .iter()
            .filter_map(|frame| row_with(frame, "fresh answer").map(|row| row[0].paint.fg))
            .collect();
        let brightness = |c: u32| (c >> 16) + ((c >> 8) & 0xff) + (c & 0xff);
        assert!(
            colours
                .windows(2)
                .all(|w| brightness(w[1]) >= brightness(w[0])),
            "{colours:x?}"
        );
        assert_ne!(*colours.last().unwrap(), NIGHT.bg, "ends visible");
        assert!(
            brightness(colours[2]) > brightness(NIGHT.bg),
            "visible by frame 3"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn scrolling_glides_and_lands_on_whole_rows() {
        let (mut chat, dir) = chat();
        chat.dispatch(Action::Append(lines(60)));
        let mut t = Instant::now();
        chat.frame_at(COLS, ROWS, t);
        settle(&mut chat, &mut t, 60);
        let before = text(&chat.frame_at(COLS, ROWS, t));
        chat.scroll_by(10);
        t += FRAME;
        let first = text(&chat.frame_at(COLS, ROWS, t));
        assert_ne!(first, before, "the first frame already moves");
        let frames = settle(&mut chat, &mut t, 60);
        let end = text(frames.last().unwrap());
        assert!(
            frames.len() > 3,
            "it glides, it doesn't jump ({} frames)",
            frames.len()
        );
        // Same as a direct jump.
        let (mut snap, dir2) = chat_like(&before);
        assert_eq!(end, snap(10), "lands where an instant scroll would");
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(dir2);
    }

    /// A reduced-motion chat with the same content, scrolled by `rows`.
    fn chat_like(_: &[String]) -> (impl FnMut(isize) -> Vec<String>, std::path::PathBuf) {
        let (chat, dir) = chat();
        let mut chat = chat.with_reduced_motion(true);
        chat.dispatch(Action::Append(lines(60)));
        let t = Instant::now();
        chat.frame_at(COLS, ROWS, t);
        (
            move |rows| {
                chat.scroll_by(rows);
                text(&chat.frame_at(COLS, ROWS, t))
            },
            dir,
        )
    }

    #[test]
    fn pixel_clients_get_fractions_grid_clients_whole_rows() {
        let (chat_px, dir) = chat();
        let mut chat_px = chat_px.with_pixels();
        let (mut grid, dir2) = chat();
        let mut t = Instant::now();
        for chat in [&mut chat_px, &mut grid] {
            chat.dispatch(Action::Append(lines(60)));
            chat.frame_at(COLS, ROWS, t);
        }
        settle(&mut chat_px, &mut t.clone(), 60);
        settle(&mut grid, &mut t.clone(), 60);
        chat_px.scroll_by(5);
        grid.scroll_by(5);
        t += FRAME * 4;
        let mut fractions = 0;
        for _ in 0..20 {
            t += FRAME;
            let a = chat_px.frame_at(COLS, ROWS, t);
            let b = grid.frame_at(COLS, ROWS, t);
            assert!((0.0..1.0).contains(&a.shift));
            fractions += usize::from(a.shift > 0.0);
            assert_eq!(b.shift, 0.0);
            assert!(b.above.is_none());
            if a.shift > 0.0 {
                assert!(a.above.is_some(), "the row above peeks in");
            }
        }
        assert!(fractions > 0, "pixel scrolling moved by fractions");
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(dir2);
    }

    #[test]
    fn a_terminal_scrolls_in_steps_not_glides() {
        let (chat, dir) = chat();
        let mut chat = chat.with_snap_scroll();
        chat.dispatch(Action::Append(lines(60)));
        let mut t = Instant::now();
        chat.frame_at(COLS, ROWS, t);
        settle(&mut chat, &mut t, 60);
        let before = text(&chat.frame_at(COLS, ROWS, t));
        chat.wheel(3.0);
        let after = text(&chat.frame_at(COLS, ROWS, t));
        assert_eq!(chat.motions.value(&super::Anim::Scroll), Some(3.0));
        assert!(!chat.animating(), "nothing left to glide");
        assert_ne!(before, after, "the next frame is already there");
        // The same rows a glided scroll would only reach frames later.
        t += FRAME * 40;
        assert_eq!(text(&chat.frame_at(COLS, ROWS, t)), after);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn retargeting_mid_scroll_is_continuous() {
        let (chat, dir) = chat();
        let mut chat = chat.with_pixels();
        chat.dispatch(Action::Append(lines(80)));
        let mut t = Instant::now();
        chat.frame_at(COLS, ROWS, t);
        settle(&mut chat, &mut t, 60);
        chat.scroll_by(20);
        let mut offsets = Vec::new();
        for frame in 0..30 {
            if frame == 4 {
                chat.scroll_by(-20);
            }
            t += FRAME;
            chat.frame_at(COLS, ROWS, t);
            offsets.push(chat.motions.value(&super::Anim::Scroll).unwrap());
        }
        let jumps: Vec<f64> = offsets.windows(2).map(|w| (w[1] - w[0]).abs()).collect();
        let fastest_before = jumps[..3].iter().cloned().fold(0.0, f64::max);
        let fastest_after = jumps[3..].iter().cloned().fold(0.0, f64::max);
        assert!(
            fastest_after <= fastest_before,
            "turning adds no jump: {offsets:?}"
        );
        assert!(
            offsets[4] > offsets[3],
            "still moving up right after the turn"
        );
        assert!(*offsets.last().unwrap() < 0.01, "returns to the bottom");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn new_content_while_scrolled_up_keeps_the_view_still() {
        let (mut chat, dir) = chat();
        chat.dispatch(Action::Append(lines(60)));
        let mut t = Instant::now();
        chat.frame_at(COLS, ROWS, t);
        settle(&mut chat, &mut t, 60);
        chat.scroll_by(12);
        settle(&mut chat, &mut t, 60);
        let before = text(&chat.frame_at(COLS, ROWS, t));
        chat.dispatch(Action::Append("a new answer below\n".into()));
        t += FRAME;
        let after = text(&chat.frame_at(COLS, ROWS, t));
        assert_eq!(
            after[..ROWS - 3],
            before[..ROWS - 3],
            "reading position unchanged"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rewinding_the_chat_fades_it_back_in_with_the_prompt_in_the_box() {
        use shroom_harness::ai::Message;
        let (mut chat, dir) = chat();
        let doc = chat.client.app().selected().unwrap().id;
        // Two prompts; the second is where we go back to.
        chat.dispatch(Action::Append(format!(
            "{}first answer\n\n",
            crate::user_turn("one")
        )));
        let body = chat.client.app().selected().unwrap().body.len();
        chat.dispatch(Action::Append(format!(
            "{}second answer\n\n",
            crate::user_turn("two")
        )));
        let marks = chat.checkpoints(doc);
        shroom_harness::engine::git::save_marks(
            &marks,
            &[
                shroom_harness::engine::git::Mark::new("one", 0, 0),
                shroom_harness::engine::git::Mark::new("two", body, 2),
            ],
        );
        let exact = vec![
            Message::user("one"),
            Message::assistant(vec![shroom_harness::ai::Content::Text {
                text: "first answer".into(),
            }]),
            Message::user("two"),
            Message::assistant(vec![shroom_harness::ai::Content::Text {
                text: "second answer".into(),
            }]),
        ];
        chat.save_conversation(doc, &exact);
        let mut t = Instant::now();
        chat.frame_at(COLS, ROWS, t);
        settle(&mut chat, &mut t, 60);

        // esc esc opens the prompts, newest first; then what to restore.
        chat.key(Key::Esc, Mods::default());
        chat.key(Key::Esc, Mods::default());
        assert_eq!(chat.pick, super::Pick::Rewind);
        assert!(chat.picker.matches()[0].label.starts_with("two"));
        chat.key(Key::Enter, Mods::default());
        assert_eq!(chat.pick, super::Pick::RewindHow);
        let labels: Vec<String> = chat
            .picker
            .matches()
            .iter()
            .map(|item| item.label.clone())
            .collect();
        assert_eq!(
            labels,
            ["Restore conversation", "Never mind"],
            "no snapshot, no code options"
        );
        chat.key(Key::Enter, Mods::default());

        assert_eq!(chat.editor.text(), "two", "the prompt is back in the box");
        let body = chat.client.app().selected().unwrap().body.clone();
        assert!(
            body.contains("first answer") && !body.contains("second answer"),
            "{body}"
        );
        assert_eq!(chat.load_conversation(doc).unwrap(), exact[..2].to_vec());
        assert_eq!(
            shroom_harness::engine::git::marks(&marks).len(),
            1,
            "later marks dropped"
        );
        // The chat fades back in from the background, then settles.
        t += FRAME;
        let first = chat.frame_at(COLS, ROWS, t);
        let row = row_with(&first, "first answer").expect("shown");
        assert_eq!(row[0].paint.fg, NIGHT.bg, "fades in from the background");
        let frames = settle(&mut chat, &mut t, 60);
        let last = row_with(frames.last().unwrap(), "first answer").unwrap();
        assert_ne!(last[0].paint.fg, NIGHT.bg);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn density_starts_compact_and_cycles_through_the_palette() {
        use crate::chat::{Command, Settings};
        let (mut chat, dir) = chat();
        assert_eq!(chat.density(), -2, "compact on desktops by default");
        let row = chat.density_row();
        assert_eq!(row.0, Command::Density);
        assert!(row.1.contains("compact → default"), "{}", row.1);
        let seen: Vec<i8> = (0..3)
            .map(|_| {
                chat.run_command(Command::Density);
                chat.density()
            })
            .collect();
        assert_eq!(seen, [0, -1, -2]);
        // Remembered across restarts.
        chat.run_command(Command::Density);
        let saved = Settings::load(&chat.app);
        assert_eq!(saved.density, 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_sidebar_glides_open_and_shut() {
        let (chat, dir) = chat();
        let mut chat = chat.with_pixels();
        let mut t = Instant::now();
        let open = |chat: &mut Chat, t: Instant| {
            chat.frame_at(COLS, ROWS, t)
                .chrome
                .expect("pixel frames carry chrome")
                .sidebar
        };
        assert_eq!(open(&mut chat, t), 1.0, "shown at start");
        chat.key(
            Key::Char('b'),
            Mods {
                ctrl: true,
                ..Mods::default()
            },
        );
        let mut shown = Vec::new();
        for _ in 0..40 {
            t += FRAME;
            shown.push(open(&mut chat, t));
        }
        assert!(shown[0] > 0.8, "starts from open: {shown:?}");
        assert!(
            shown.windows(2).all(|w| w[1] <= w[0] + 1e-6),
            "monotonic: {shown:?}"
        );
        let settled = shown.iter().position(|v| *v < 0.01).expect("closes");
        assert!(settled * 16 < 320, "settles in {} ms", settled * 16);
        assert_eq!(*shown.last().unwrap(), 0.0, "ends exactly hidden");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn switching_sessions_fades_the_transcript_in() {
        let (mut chat, dir) = chat();
        chat.dispatch(Action::Append("first session text\n".into()));
        let mut t = Instant::now();
        chat.frame_at(COLS, ROWS, t);
        settle(&mut chat, &mut t, 60);
        chat.key(
            Key::Char('n'),
            Mods {
                ctrl: true,
                ..Mods::default()
            },
        );
        chat.dispatch(Action::Append("second session text\n".into()));
        t += FRAME;
        let first = chat.frame_at(COLS, ROWS, t);
        let row = row_with(&first, "second session text").expect("shown");
        assert_eq!(row[0].paint.fg, NIGHT.bg, "fades in from the background");
        let frames = settle(&mut chat, &mut t, 60);
        let last = row_with(frames.last().unwrap(), "second session text").unwrap();
        assert_ne!(last[0].paint.fg, NIGHT.bg);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_sent_prompt_glides_to_the_top_with_room_for_its_answer() {
        let (chat, dir) = chat();
        let mut chat = chat.with_pixels();
        let mut t = Instant::now();
        chat.dispatch(Action::Append(format!(
            "{}an earlier answer\n",
            crate::user_turn("first")
        )));
        chat.frame_at(COLS, ROWS, t);
        settle(&mut chat, &mut t, 60);
        let at = |frame: &Frame| {
            frame.rows[..frame.viewport]
                .iter()
                .position(|row| row.iter().any(|run| run.text.contains("second")))
        };
        chat.dispatch(Action::Append(crate::user_turn("second")));
        t += FRAME;
        let first = chat.frame_at(COLS, ROWS, t);
        let start = at(&first);
        let frames = settle(&mut chat, &mut t, 60);
        let tops: Vec<usize> = frames.iter().filter_map(at).collect();
        let end = *tops.last().expect("the prompt is shown");
        assert_eq!(end, 1, "ends at the top, one row of air above it");
        assert!(
            start.is_none_or(|start| start > end),
            "starts lower and glides up: {start:?} → {end}"
        );
        assert!(
            tops.windows(2).all(|p| p[1] <= p[0]),
            "never back down: {tops:?}"
        );
        // The glide lands well before the new rows finish fading in (500 ms).
        let landed = tops.iter().position(|top| *top == end).unwrap_or(0);
        assert!(landed * 16 <= 320, "lands after {} ms", landed * 16);
        assert!(
            frames.len() * 16 <= 520,
            "settles in {} ms",
            frames.len() * 16
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn effort_menu_scales_and_fades_on_the_menu_springs_both_ways() {
        let (chat, dir) = chat();
        let mut chat = chat.with_pixels();
        let mut t = Instant::now();
        chat.frame_at(COLS, ROWS, t);
        chat.toggle_effort_panel();
        t += FRAME;
        let panel = |frame: &Frame| frame.chrome.as_ref().unwrap().effort.clone().unwrap();
        let first = panel(&chat.frame_at(COLS, ROWS, t));
        assert!(first.expanded);
        assert!(first.open < 0.5 && first.scale < 0.9, "{first:?}");
        let frames = settle(&mut chat, &mut t, 40);
        // Opacity on fast effects: no bounce, in well under 120 ms.
        let opens: Vec<f32> = frames.iter().map(|f| panel(f).open).collect();
        assert!(opens.windows(2).all(|p| p[1] >= p[0]), "{opens:?}");
        assert!(opens[5] > 0.9, "{opens:?}");
        // Scale on fast spatial: 0.8 → past 1 → 1.
        let scales: Vec<f32> = frames.iter().map(|f| panel(f).scale).collect();
        let peak = scales.iter().cloned().fold(0.0, f32::max);
        assert!(peak > 1.0 && peak < 1.03, "{scales:?}");
        assert!(scales[6] > 0.8 + 0.9 * 0.2, "90 % in 120 ms: {scales:?}");
        let last = panel(frames.last().unwrap());
        assert_eq!((last.open, last.scale), (1.0, 1.0));
        assert!(
            frames.len() * 16 <= 400,
            "settles: {} ms",
            frames.len() * 16
        );
        // ↓ picks the next level; the menu stays.
        let before = last.selected;
        chat.key(Key::Down, Mods::default());
        t += FRAME;
        let after = panel(&chat.frame_at(COLS, ROWS, t));
        assert_eq!(after.selected, (before + 1).min(after.levels.len() - 1));
        assert!(after.expanded);
        // Esc: the same springs back to 0.8 and transparent.
        chat.key(Key::Esc, Mods::default());
        t += FRAME;
        assert!(!panel(&chat.frame_at(COLS, ROWS, t)).expanded);
        let frames = settle(&mut chat, &mut t, 40);
        let gone = panel(frames.last().unwrap());
        assert_eq!(gone.open, 0.0);
        assert!((gone.scale - 0.8).abs() < 1e-6, "{}", gone.scale);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn popup_unfolds_with_zerons_dialog_in_and_folds_away() {
        let (mut chat, dir) = chat();
        for _ in 0..3 {
            chat.dispatch(Action::New);
        }
        let mut t = Instant::now();
        chat.frame_at(COLS, ROWS, t);
        settle(&mut chat, &mut t, 60);
        chat.key(
            Key::Char('p'),
            Mods {
                ctrl: true,
                ..Mods::default()
            },
        );
        t += FRAME;
        let first = chat
            .frame_at(COLS, ROWS, t)
            .popup
            .expect("visible from the first frame");
        assert!(first.open < 0.2, "starts nearly closed: {}", first.open);
        let full = super::PICKER_ROWS.min(4) + 1;
        assert!(
            first.rows.len() < full,
            "rows unfold ({} of {full})",
            first.rows.len()
        );
        let frames = settle(&mut chat, &mut t, 60);
        let opens: Vec<f64> = frames
            .iter()
            .map(|f| f.popup.as_ref().unwrap().open)
            .collect();
        // zeron's dialog-in: 180 ms on `ease`, monotonic, no overshoot.
        assert!(
            opens.windows(2).all(|pair| pair[1] >= pair[0]),
            "opens steadily: {opens:?}"
        );
        assert!(opens.iter().all(|open| *open <= 1.0));
        assert!(frames.len() * 16 <= 220, "{} ms", frames.len() * 16);
        let open = frames.last().unwrap().popup.as_ref().unwrap();
        assert_eq!(open.open, 1.0);
        assert!(open.rows.len() >= 4, "all rows once open");

        chat.key(Key::Esc, Mods::default());
        t += FRAME;
        let closing = chat
            .frame_at(COLS, ROWS, t)
            .popup
            .expect("still drawn while closing");
        assert!(closing.open > 0.5);
        let frames = settle(&mut chat, &mut t, 60);
        assert!(frames.last().unwrap().popup.is_none(), "gone once closed");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn moving_the_selection_fades_the_highlight_onto_the_new_item() {
        let (mut chat, dir) = chat();
        for _ in 0..3 {
            chat.dispatch(Action::New);
        }
        let mut t = Instant::now();
        chat.frame_at(COLS, ROWS, t);
        chat.key(
            Key::Char('p'),
            Mods {
                ctrl: true,
                ..Mods::default()
            },
        );
        settle(&mut chat, &mut t, 60);
        let before = chat.picker.index();
        chat.key(Key::Up, Mods::default());
        if chat.picker.index() == before {
            chat.key(Key::Down, Mods::default());
        }
        assert_ne!(chat.picker.index(), before, "the selection moved");
        t += FRAME;
        let popup = chat.frame_at(COLS, ROWS, t).popup.unwrap();
        let band = |popup: &crate::popup::Popup| {
            popup
                .rows
                .iter()
                .find(|row| row[0].text.starts_with('▌'))
                .and_then(|row| row[1].paint.bg)
        };
        assert_eq!(
            band(&popup),
            Some(NIGHT.surface),
            "fresh highlight starts at the card it sits on"
        );
        let frames = settle(&mut chat, &mut t, 60);
        assert_eq!(
            band(frames.last().unwrap().popup.as_ref().unwrap()),
            Some(NIGHT.select)
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_margin_beside_the_column_points_at_nothing() {
        let (mut chat, dir) = chat();
        let t = Instant::now();
        chat.frame_at(COLS, ROWS, t);
        chat.steer = Some(std::sync::Arc::new(std::sync::Mutex::new(vec![
            "queued text".to_string(),
        ])));
        // A wide window: the reading column is centered, with margins beside it.
        let frame = chat.frame_at(200, ROWS, t);
        let rows = text(&frame);
        let at = rows
            .iter()
            .position(|row| row.contains("queued text"))
            .unwrap_or_else(|| panic!("the queue is listed: {rows:?}"));
        let margin = frame.column.start;
        assert!(margin > 0, "a wide window centers the column: {margin}");

        assert!(
            !chat.hover_row(at, margin - 1),
            "beside the column the row does not lift"
        );
        assert!(
            !chat.hover_row(at, margin + frame.column.len()),
            "nor past its other edge"
        );
        assert!(chat.hover_row(at, margin + 2), "on it, it lifts");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_queued_message_lists_above_the_prompt_and_drops_on_click() {
        let (mut chat, dir) = chat();
        let t = Instant::now();
        chat.frame_at(COLS, ROWS, t);
        let queue: shroom_harness::engine::Inbox =
            std::sync::Arc::new(std::sync::Mutex::new(vec![
                "first thing".to_string(),
                "second thing".to_string(),
            ]));
        chat.steer = Some(queue.clone());
        let before = chat.frame_at(COLS, ROWS, t);
        let rows = text(&before);
        let at = rows
            .iter()
            .position(|row| row.contains("first thing"))
            .unwrap_or_else(|| panic!("the queue is listed: {rows:?}"));
        assert!(
            rows.iter().any(|row| row.contains("second thing")),
            "every message gets a row: {rows:?}"
        );
        assert!(
            !rows[at].contains('×'),
            "no mark until the pointer: {:?}",
            rows[at]
        );
        assert!(at > before.viewport, "queued rows sit under the transcript");

        assert!(chat.hover_row(at, 4), "the row takes the hover");
        let frame = chat.frame_at(COLS, ROWS, t);
        let rows = text(&frame);
        assert!(
            rows[at].contains('×'),
            "the drop mark shows: {:?}",
            rows[at]
        );
        let mark = |frame: &Frame| {
            frame.rows[at]
                .iter()
                .find(|run| run.text.contains('×'))
                .expect("the drop mark")
                .paint
                .fg
        };
        assert_eq!(mark(&frame), NIGHT.muted, "dim under the pointer");
        // On the × itself it turns red: a click there drops the message.
        assert!(chat.hover_row(at, COLS - 2), "the × is its own target");
        assert_eq!(
            mark(&chat.frame_at(COLS, ROWS, t)),
            NIGHT.error,
            "red on the ×"
        );

        chat.click(at, COLS - 2, 1, Mods::default());
        assert_eq!(
            *queue.lock().unwrap(),
            ["second thing"],
            "the click drops that message alone"
        );
        let rows = text(&chat.frame_at(COLS, ROWS, t));
        assert!(
            !rows.iter().any(|row| row.contains("first thing")),
            "{rows:?}"
        );
        assert!(
            rows.iter().any(|row| row.contains("second thing")),
            "{rows:?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_terminal_screen_becomes_styled_rows() {
        let mut parser = tui_term::vt100::Parser::new(2, 20, 0);
        parser.process(b"hello\r\n\x1b[1;31mRED\x1b[0m plain");
        let rows = Chat::screen_rows(parser.screen(), 20, 2);
        let text = |row: &[crate::layout::Run]| {
            row.iter().map(|run| run.text.as_str()).collect::<String>()
        };
        assert!(text(&rows[0]).contains("hello"), "{}", text(&rows[0]));
        let red = rows[1]
            .iter()
            .find(|run| run.text.contains("RED"))
            .expect("the RED run");
        assert!(red.paint.bold, "{red:?}");
        assert_eq!(red.paint.fg, 0xcd0000, "{red:?}");
        assert!(text(&rows[1]).contains("plain"), "{}", text(&rows[1]));

        // Bare newlines return the carriage (the ONLCR our ptys skip):
        // without it "cd" staircases to column 2 instead of column 0.
        let mut parser = tui_term::vt100::Parser::new(2, 20, 0);
        parser.process(&Chat::onlcr(b"ab\ncd"));
        let rows = Chat::screen_rows(parser.screen(), 20, 2);
        assert!(rows[1][0].text.starts_with("cd"), "{rows:?}");
    }

    #[test]
    fn a_job_row_stops_the_job_on_its_cross_and_opens_its_log_elsewhere() {
        let (mut chat, dir) = chat();
        let doc = chat.client.app().selected().unwrap().id;
        let (outbox, _rx) = std::sync::mpsc::channel();
        let jobs = super::jobs_of(&chat.worker.doc_jobs, doc, &outbox);
        // Jobs need a runtime; the dock only reads them, so it stays up.
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let limits = || shroom_harness::js::Limits {
            timeout: std::time::Duration::from_secs(10),
            jobs: jobs.clone(),
            ..Default::default()
        };
        let start = |code: &str| {
            let (log, _calls) = tokio::sync::mpsc::unbounded_channel();
            rt.block_on(shroom_harness::js::run(code, &dir, limits(), log));
        };
        start("await sh('echo hello from the job; sleep 30', {interactive: true})");
        let mut t = Instant::now();
        chat.frame_at(COLS, ROWS, t);
        let frame = chat.frame_at(COLS, ROWS, t);
        let rows = text(&frame);
        let at = rows
            .iter()
            .position(|row| row.contains("⏵ j1"))
            .unwrap_or_else(|| panic!("the job is in the dock: {rows:?}"));
        assert!(at > frame.viewport, "below the transcript: {rows:?}");
        assert!(
            !rows[at].contains('×'),
            "no button until the pointer: {:?}",
            rows[at]
        );

        // The pointer on the row brings the × out dim, at the row's end.
        assert!(chat.hover_row(at, 4), "the row takes the hover");
        let frame = chat.frame_at(COLS, ROWS, t);
        assert!(text(&frame)[at].contains('×'), "{:?}", text(&frame)[at]);
        let cross = |frame: &Frame| {
            frame.rows[at]
                .iter()
                .find(|run| run.text.contains('×'))
                .expect("the mark")
                .paint
                .fg
        };
        assert_eq!(cross(&frame), NIGHT.muted, "dim under the pointer");

        // On the × itself it turns red.
        assert!(chat.hover_row(at, COLS - 2), "the × is its own target");
        assert!(chat.crossed());
        let frame = chat.frame_at(COLS, ROWS, t);
        assert_eq!(cross(&frame), NIGHT.error, "red on the ×");

        // Clicking it stops the job: the row goes at once.
        chat.click(at, COLS - 2, 1, Mods::default());
        assert!(jobs.running().is_empty(), "stopped");
        assert!(
            chat.notice
                .clone()
                .unwrap_or_default()
                .contains("stopped j1"),
            "{:?}",
            chat.notice
        );

        // Anywhere else on a row opens its log, live, over everything.
        start("await sh('echo line one; echo line two; sleep 30', {interactive: true})");
        t += FRAME;
        let rows = text(&chat.frame_at(COLS, ROWS, t));
        let at = rows
            .iter()
            .position(|row| row.contains("⏵ j2"))
            .unwrap_or_else(|| panic!("the second job: {rows:?}"));
        chat.click(at, 6, 1, Mods::default());
        assert!(chat.log.is_some(), "the dialog opened");
        let frames = settle(&mut chat, &mut t, 60);
        let popup = frames.last().unwrap().popup.clone().expect("a dialog");
        assert!(popup.title.contains("j2"), "{:?}", popup.title);
        let status: String = popup.rows[0].iter().map(|run| run.text.as_str()).collect();
        assert!(status.starts_with("running "), "{status:?}");
        let shown: Vec<String> = popup
            .rows
            .iter()
            .map(|row| row.iter().map(|run| run.text.as_str()).collect())
            .collect();
        assert!(
            shown.iter().any(|row| row.contains("line one"))
                && shown.iter().any(|row| row.contains("line two")),
            "its output is in the dialog: {shown:?}"
        );
        // Esc closes it, and the transcript has the keys again.
        chat.key(Key::Esc, Mods::default());
        assert!(chat.log.is_none());
        let frames = settle(&mut chat, &mut t, 60);
        assert!(
            frames.last().unwrap().popup.is_none(),
            "the dialog folded away"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn notices_fade_in_and_the_context_meter_counts() {
        let (mut chat, dir) = chat();
        let mut t = Instant::now();
        chat.frame_at(COLS, ROWS, t);
        chat.notice("✓ saved");
        t += FRAME;
        let status = chat.frame_at(COLS, ROWS, t).rows.last().unwrap().clone();
        assert!(status[0].text.contains("saved"));
        assert_eq!(status[0].paint.fg, NIGHT.bg, "notice starts invisible");
        let frames = settle(&mut chat, &mut t, 60);
        assert_eq!(
            frames.last().unwrap().rows.last().unwrap()[0].paint.fg,
            crate::layout::ACCENT.fg
        );

        let doc = chat.client.app().selected().unwrap().id;
        chat.context.insert(doc, 0.2);
        chat.notice = None;
        t += FRAME;
        chat.frame_at(COLS, ROWS, t);
        settle(&mut chat, &mut t, 60);
        chat.context.insert(doc, 0.8);
        let mut shown = Vec::new();
        for _ in 0..40 {
            t += FRAME;
            let frame = chat.frame_at(COLS, ROWS, t);
            let status: String = frame
                .rows
                .get(frame.info)
                .expect("the info row")
                .iter()
                .map(|r| r.text.as_str())
                .collect();
            let at = status.find("context ").expect(&status) + 8;
            let percent: u32 = status[at..].split('%').next().unwrap().parse().unwrap();
            shown.push(percent);
        }
        assert_eq!(
            shown[0], 20,
            "the change starts from the old value: {shown:?}"
        );
        assert!(shown[2] > 20 && shown[2] < 80, "counts through: {shown:?}");
        assert!(shown.windows(2).all(|w| w[1] >= w[0]), "{shown:?}");
        assert_eq!(*shown.last().unwrap(), 80);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_context_meter_moves_with_each_tool_round() {
        use super::AgentUpdate;
        use shroom_harness::ai::Message;
        let (mut chat, dir) = chat();
        let doc = chat.client.app().selected().unwrap().id;
        chat.live_doc = Some(doc);
        chat.apply(AgentUpdate::Checkpoint(vec![Message::user("hi")]));
        let before = chat.context[&doc];
        chat.apply(AgentUpdate::Checkpoint(vec![
            Message::user("hi"),
            Message::assistant(Vec::new()),
            Message::tool("call", "x".repeat(40_000)),
        ]));
        let after = chat.context[&doc];
        assert!(
            after > before,
            "the meter grew during the run: {before} -> {after}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_spinner_reads_each_calls_cache_share() {
        use super::AgentUpdate;
        use shroom_harness::ai::Usage;
        let (mut chat, dir) = chat();
        let doc = chat.client.app().selected().unwrap().id;
        chat.live_doc = Some(doc);
        chat.clock.start();
        let t = Instant::now();
        let shown = |chat: &mut Chat, t: Instant| text(&chat.frame_at(140, 30, t)).join("\n");
        chat.apply(AgentUpdate::Usage(Usage {
            input: 1000,
            output: 100,
            cache_read: 800,
            cache_write: 0,
        }));
        let first = shown(&mut chat, t);
        assert!(first.contains("80% reused"), "{first}");
        // The next model call: 1500 prompt tokens, 400 of them cached.
        chat.apply(AgentUpdate::Usage(Usage {
            input: 2500,
            output: 150,
            cache_read: 1200,
            cache_write: 200,
        }));
        let second = shown(&mut chat, t + FRAME);
        assert!(second.contains("27% reused"), "{second}");
        assert!(
            !second.contains("80% reused"),
            "it replaced the old share: {second}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_spinner_line_stays_inside_the_column() {
        use super::{AgentUpdate, COLUMN, waiting_rows, working_rows};
        use shroom_harness::ai::Usage;
        let (mut chat, dir) = chat();
        let doc = chat.client.app().selected().unwrap().id;
        chat.live_doc = Some(doc);
        chat.clock.start();
        chat.apply(AgentUpdate::Usage(Usage {
            input: 100_000,
            output: 123_456,
            cache_read: 99_000,
            cache_write: 0,
        }));
        chat.last_data = Instant::now() - std::time::Duration::from_secs(30);
        chat.attempt_no = 2;
        let t = Instant::now();
        for window in [80, 60, 48, 40, 30, 20, 10] {
            let frame = chat.frame_at(window, 40, t + FRAME);
            let at = frame
                .busy
                .unwrap_or_else(|| panic!("no spinner at {window}"));
            let row = &frame.rows[at];
            let line: String = row.iter().map(|run| run.text.as_str()).collect();
            let width = window.min(COLUMN) - 2;
            let got = crate::layout::width(row);
            assert!(
                got <= width,
                "{window}: {line:?} is {got} cells, column is {width}"
            );
            assert!(line.starts_with("✻ "), "{window}: {line:?}");
        }
        let frame = chat.frame_at(40, 40, t + FRAME);
        let at = frame.busy.unwrap();
        let tail: String = frame.rows[at..]
            .iter()
            .take_while(|row| {
                let line: String = row.iter().map(|run| run.text.as_str()).collect();
                line.starts_with("✻ ") || line.starts_with("  ")
            })
            .map(|row| row.iter().map(|run| run.text.as_str()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        for want in [
            "esc to stop",
            "reused",
            "tokens written",
            "no data 30s",
            "try 2",
        ] {
            assert!(tail.contains(want), "{want:?} missing from {tail:?}");
        }
        for word in crate::SPINNER {
            let rows = working_rows(
                word,
                123.0,
                123456,
                Some(99.0),
                Some("no data 30s · try 2"),
                20,
            );
            assert!(!rows.is_empty(), "{word}");
            for row in rows {
                assert!(crate::layout::width(&row) <= 20, "{word}: {row:?}");
            }
        }
        for row in waiting_rows("↻ rate limited · retry 1/3 in 5s ", 12.0, 24) {
            assert!(crate::layout::width(&row) <= 24, "{row:?}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_bottom_section_keeps_its_data_and_fits() {
        use super::{AgentUpdate, COLUMN};
        use shroom_harness::ai::Usage;
        let (mut chat, dir) = chat();
        chat.dispatch(Action::Append("hello\n".into()));
        chat.paste("one\ntwo\nthree\nfour\nfive");
        let doc = chat.client.app().selected().unwrap().id;
        let levels = chat.effort_levels();
        chat.set_effort_at(levels.len().saturating_sub(1));
        chat.context.insert(doc, 0.84);
        chat.live_doc = Some(doc);
        chat.clock.start();
        chat.apply(AgentUpdate::Usage(Usage {
            input: 1_000,
            output: 12_345,
            cache_read: 800,
            cache_write: 0,
        }));
        chat.last_data = Instant::now() - std::time::Duration::from_secs(20);
        chat.attempt_no = 2;
        let t = Instant::now();
        for (window, rows) in [
            (100, 24),
            (80, 24),
            (60, 16),
            (48, 12),
            (40, 12),
            (30, 10),
            (20, 10),
        ] {
            let frame = chat.frame_at(window, rows, t + FRAME);
            assert_eq!(frame.rows.len(), rows, "{window}x{rows}");
            for row in &frame.rows {
                assert!(
                    crate::layout::width(row) <= window,
                    "{window}x{rows}: {row:?}"
                );
            }
            let info: String = frame.rows[frame.info]
                .iter()
                .map(|run| run.text.as_str())
                .collect();
            assert!(info.contains('%'), "{window}: no context in {info:?}");
            if window >= 80 {
                let lead = info.len() - info.trim_start().len();
                assert!(lead >= 15, "{window}: info stays on the right: {info:?}");
            }
            if window >= 30 {
                assert!(
                    info.matches(" · ").count() >= 2,
                    "{window}: session, model and thinking all shown: {info:?}"
                );
            }
            if window >= 48 {
                assert!(info.contains("untitled-1"), "{window}: {info:?}");
                assert!(info.contains("deepseek-flash"), "{window}: {info:?}");
                assert!(
                    info.contains("thinking") || info.contains("max"),
                    "{window}: thinking level shown: {info:?}"
                );
                assert!(info.contains("context 84%"), "{window}: {info:?}");
                let at = frame.busy.expect("the spinner lead is visible");
                let tail: String = frame.rows[at..frame.viewport]
                    .iter()
                    .map(|row| row.iter().map(|run| run.text.as_str()).collect::<String>())
                    .collect::<Vec<_>>()
                    .join("\n");
                for want in [
                    "tokens written",
                    "reused",
                    "no data 20s",
                    "try 2",
                    "esc to stop",
                ] {
                    assert!(
                        tail.contains(want),
                        "{window}: {want:?} missing from {tail:?}"
                    );
                }
            }
            // The hint/notice line is always on screen, last.
            assert!(frame.status + 1 == rows, "{window}x{rows}");
            let _ = COLUMN;
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_prompt_box_grows_a_row_at_a_time() {
        let (mut chat, dir) = chat();
        let mut t = Instant::now();
        chat.frame_at(COLS, ROWS, t);
        chat.paste("one\ntwo\nthree\nfour\nfive");
        let mut heights = Vec::new();
        for _ in 0..30 {
            t += FRAME;
            let frame = chat.frame_at(COLS, ROWS, t);
            heights.push(ROWS - 3 - frame.viewport);
        }
        assert_eq!(heights[0], 1, "starts at its old height: {heights:?}");
        assert!(
            heights.windows(2).all(|w| w[1] >= w[0] && w[1] - w[0] <= 2),
            "{heights:?}"
        );
        assert_eq!(*heights.last().unwrap(), 5);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn reduced_motion_shows_every_end_state_at_once() {
        let (chat, dir) = chat();
        let mut chat = chat.with_reduced_motion(true);
        chat.dispatch(Action::Append(lines(40)));
        let t = Instant::now();
        chat.frame_at(COLS, ROWS, t);
        chat.dispatch(Action::Append("new row\n".into()));
        chat.key(
            Key::Char('p'),
            Mods {
                ctrl: true,
                ..Mods::default()
            },
        );
        chat.notice("✓ hi");
        let frame = chat.frame_at(COLS, ROWS, t);
        assert!(!chat.motions.active());
        assert_eq!(frame.popup.unwrap().open, 1.0);
        assert_ne!(frame.rows.last().unwrap()[0].paint.fg, NIGHT.bg);
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// The palette, deleting sessions from the picker, and shift+tab, driven
/// through `Chat::key` like both clients.
#[cfg(test)]
mod key_tests {
    use super::{
        Chat, Key, Mode, Mods, Outcome, Pick, Precompacted, USAGE_REFRESH, conversation_hash,
    };
    use shroom_core::Action;

    const CTRL: Mods = Mods {
        ctrl: true,
        shift: false,
        alt: false,
    };
    const NONE: Mods = Mods {
        ctrl: false,
        shift: false,
        alt: false,
    };

    fn chat() -> (Chat, std::path::PathBuf) {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("shroom-keys-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        (Chat::open_in(dir.clone()), dir)
    }

    #[test]
    fn esc_stops_the_answer_and_keeps_the_box() {
        let (mut chat, dir) = chat();
        chat.paste("a long question");
        chat.key(Key::Enter, NONE);
        assert!(chat.cancel.is_some(), "a run to cancel");
        typed(&mut chat, "typed while it runs");
        chat.key(Key::Esc, NONE);
        assert_eq!(
            chat.editor.text(),
            "typed while it runs",
            "esc keeps the text"
        );
        idle(&mut chat);
        assert!(chat.cancel.is_none());
        // Nothing running: esc only lets go of a selection, text and all.
        chat.editor.select_all();
        chat.key(Key::Esc, NONE);
        assert!(chat.editor.selection().is_none());
        assert_eq!(chat.editor.text(), "typed while it runs", "still kept");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_paste_keeps_its_text_and_drops_the_terminals_codes() {
        let (mut chat, dir) = chat();
        chat.paste("\u{1b}[200~fix the build\u{1b}[201~\n");
        assert_eq!(chat.editor.text(), "fix the build");
        chat.paste("\u{1b}[31mred\u{1b}[0m and \u{1b}]0;title\u{07}plain");
        assert_eq!(chat.editor.text(), "fix the buildred and plain");
        // The picker's filter takes the text without its newlines.
        chat.open_palette();
        chat.paste("\u{1b}[2Jmo\u{1b}[Kdel\n\n");
        assert_eq!(chat.picker.query, "model");
        let _ = std::fs::remove_dir_all(dir);
    }

    fn typed(chat: &mut Chat, text: &str) {
        for c in text.chars() {
            chat.key(Key::Char(c), NONE);
        }
    }

    /// Until the run in flight (if any) has finished, at most 5 s.
    fn idle(chat: &mut Chat) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while chat.clock.generating() && std::time::Instant::now() < deadline {
            chat.poll();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    fn sessions(chat: &Chat) -> Vec<u64> {
        chat.client.app().docs().iter().map(|doc| doc.id).collect()
    }

    #[test]
    fn ctrl_c_clears_the_box_then_quits() {
        let (mut chat, dir) = chat();
        typed(&mut chat, "draft");
        assert_eq!(chat.key(Key::Char('c'), CTRL), Outcome::Redraw);
        assert!(chat.editor.is_empty(), "first ctrl+c clears the box");
        assert_eq!(chat.notice.as_deref(), Some("ctrl+c again to quit"));
        assert_eq!(chat.key(Key::Char('c'), CTRL), Outcome::Quit);
        chat.key(Key::Char('z'), CTRL);
        assert_eq!(chat.editor.text(), "draft", "the clear is undoable");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn sessions_belong_to_their_working_directory() {
        assert_eq!(
            super::project_key(std::path::Path::new("/home/fox/x")),
            "--home-fox-x--"
        );
        let (chat, dir) = chat();
        drop(chat);
        let (a, b) = (dir.join("projects/a"), dir.join("projects/b"));
        std::fs::create_dir_all(&a).unwrap();
        let body = serde_json::to_string(&crate::user_turn("only in a")).unwrap();
        std::fs::write(
            a.join("5.json"),
            format!(r#"{{"id":5,"title":"alpha","body":{body}}}"#),
        )
        .unwrap();
        let titles = |chat: &Chat| -> Vec<String> {
            chat.client
                .app()
                .docs()
                .iter()
                .map(|d| d.title.clone())
                .collect()
        };
        assert!(titles(&Chat::open_at(dir.clone(), a)).contains(&"alpha".into()));
        assert!(!titles(&Chat::open_at(dir.clone(), b)).contains(&"alpha".into()));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn ctrl_p_opens_a_fuzzy_command_palette() {
        let (mut chat, dir) = chat();
        chat.key(Key::Char('p'), CTRL);
        assert_eq!((chat.mode, chat.pick), (Mode::Picker, Pick::Commands));
        typed(&mut chat, "nse");
        let first = chat.picker.matches()[0].label.clone();
        assert!(first.starts_with("/new "), "{first}");
        // Something in the current session, so "new" really makes one.
        chat.dispatch(Action::Append(crate::user_turn("hello")));
        let before = sessions(&chat).len();
        chat.key(Key::Enter, NONE);
        assert_eq!(sessions(&chat).len(), before + 1, "the command ran");
        assert_eq!(chat.mode, Mode::Chat);

        chat.key(Key::Char('p'), CTRL);
        typed(&mut chat, "quit");
        assert!(matches!(chat.key(Key::Enter, NONE), Outcome::Quit));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_slash_opens_the_commands_by_name() {
        let (mut chat, dir) = chat();
        chat.key(Key::Char('/'), NONE);
        assert_eq!((chat.mode, chat.pick), (Mode::Picker, Pick::Commands));
        let labels: Vec<String> = chat
            .picker
            .matches()
            .iter()
            .map(|i| i.label.clone())
            .collect();
        assert!(
            labels.iter().any(|label| label.starts_with("/help ")),
            "{labels:?}"
        );
        typed(&mut chat, "sessions");
        chat.key(Key::Enter, NONE);
        assert_eq!(chat.pick, Pick::Sessions, "enter ran the command");
        assert!(
            chat.editor.is_empty(),
            "the slash was spent, not left as draft"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_palette_and_the_slash_menu_are_one_list() {
        let (mut chat, dir) = chat();
        chat.key(Key::Char('p'), CTRL);
        let palette: Vec<String> = chat
            .picker
            .matches()
            .iter()
            .map(|i| i.label.clone())
            .collect();
        chat.key(Key::Esc, NONE);
        chat.key(Key::Char('/'), NONE);
        let slash: Vec<String> = chat
            .picker
            .matches()
            .iter()
            .map(|i| i.label.clone())
            .collect();
        assert_eq!(palette, slash, "one menu, whichever way it is opened");
        assert!(
            !palette.iter().any(|label| label.starts_with("/compaction")),
            "compaction is a setting, not a command: {palette:?}"
        );
        // Everything that can be typed is in it, under its own name.
        for spec in crate::command::ALL {
            // Stop is only in the menu while something runs; nothing to stop
            // is not an action.
            if spec.name == "stop" {
                continue;
            }
            let name = format!("/{}  ", spec.name);
            assert!(
                palette.iter().any(|label| label.starts_with(&name)),
                "{} is not in the menu: {palette:?}",
                spec.name
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn usage_is_a_command_that_shows_a_card_and_hides_it_again() {
        let (mut chat, dir) = chat();
        assert!(chat.run_slash("/usage"), "it is a command, not text");
        // No model with an endpoint chosen: the notice says what is missing.
        let notice = chat.notice.clone().unwrap_or_default();
        assert!(!notice.is_empty(), "it always answers");
        assert!(chat.frame(60, 24).widget.is_none(), "no card yet");

        let usage = shroom_harness::ai::usage::Usage {
            provider: "anthropic".into(),
            plan: Some("max".into()),
            windows: vec![shroom_harness::ai::usage::Window {
                name: "5 hour".into(),
                used: 46.0,
                resets: None,
            }],
            credit: Some("$12.00 left".into()),
            note: None,
        };
        chat.show_usage(Ok(usage));
        let card = chat.frame(60, 24).widget.expect("the card is drawn");
        assert_eq!(card.title, "anthropic · max");
        assert!(card.rows[0].contains("5 hour"), "{:?}", card.rows);
        assert!(card.rows[1].contains("$12.00 left"), "{:?}", card.rows);
        assert_eq!(chat.notice.as_deref(), Some("5 hour · 46% used"));

        // Fresh, so the same command hides the card instead of asking again.
        assert!(chat.run_slash("/usage"));
        assert!(chat.frame(60, 24).widget.is_none(), "hidden");
        assert!(!chat.usage_due(), "a hidden card asks nothing");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_card_asks_again_once_a_minute_has_passed() {
        let (mut chat, dir) = chat();
        let usage = shroom_harness::ai::usage::Usage {
            provider: "anthropic".into(),
            plan: None,
            windows: vec![shroom_harness::ai::usage::Window {
                name: "5 hour".into(),
                used: 10.0,
                resets: None,
            }],
            credit: None,
            note: None,
        };
        chat.show_usage(Ok(usage));
        assert!(chat.frame(60, 24).widget.is_some());
        assert!(!chat.usage_due(), "just read, nothing to ask");

        // A minute on: due, and the card says its reading is that old.
        chat.account_at = Some(std::time::Instant::now() - USAGE_REFRESH);
        chat.account_read = chat.account_at;
        assert!(chat.usage_due());
        let card = chat.frame(60, 24).widget.unwrap();
        assert!(card.rows.last().unwrap().starts_with("checked"), "{card:?}");

        // Poll asks once, then waits again (no model here: the ask records
        // the attempt and says why it could not start).
        assert!(chat.poll());
        assert!(!chat.poll(), "one ask per interval, not one per frame");
        // A failed refresh keeps the card it had.
        assert!(chat.frame(60, 24).widget.is_some(), "still up");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn compact_is_a_command_that_knows_when_there_is_nothing_to_do() {
        let (mut chat, dir) = chat();
        assert!(chat.run_slash("/compact"), "it is a command, not text");
        let notice = chat.notice.clone().unwrap_or_default();
        assert!(notice.contains("nothing to compact"), "{notice:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_finished_compaction_replaces_the_conversation() {
        let (mut chat, dir) = chat();
        let doc = sessions(&chat)[0];
        use shroom_harness::ai::{Content, Message};
        chat.conversations.insert(
            doc,
            vec![
                Message::user("first"),
                Message::assistant(vec![Content::Text { text: "ok".into() }]),
            ],
        );
        chat.compacted(
            "manual",
            doc,
            0,
            vec![Message::user("a summary")],
            9_000,
            400,
            "digest".into(),
        );
        assert_eq!(
            chat.conversations.get(&doc).map(Vec::len),
            Some(1),
            "the next turn sends the summary"
        );
        let transcript = chat.client.view().transcript;
        assert!(
            transcript
                .iter()
                .any(|line| line.contains("compacted on request")),
            "{transcript:?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_idle_summary_is_used_only_by_the_conversation_it_saw() {
        let (mut chat, dir) = chat();
        let doc = sessions(&chat)[0];
        use shroom_harness::ai::Message;
        let original = vec![Message::user("first"), Message::user("second")];
        let idle = || Precompacted {
            hash: conversation_hash(&original),
            messages: vec![Message::user("a summary")],
            before: 9_000,
            after: 400,
            by: "digest".into(),
        };
        chat.precompacted.insert(doc, idle());
        // The conversation moved: the summary is dropped, not used.
        let mut moved = original.clone();
        moved.push(Message::user("third"));
        chat.take_precompacted(doc, &mut moved);
        assert_eq!(moved.len(), 3, "a stale summary is not swapped in");
        assert!(!chat.precompacted.contains_key(&doc));

        chat.precompacted.insert(doc, idle());
        let mut same = original.clone();
        chat.take_precompacted(doc, &mut same);
        assert_eq!(same.len(), 1, "the idle summary is what the turn sends");
        let transcript = chat.client.view().transcript;
        assert!(
            transcript
                .iter()
                .any(|line| line.contains("compacted while idle")),
            "{transcript:?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn settings_is_a_menu_of_its_own() {
        let (mut chat, dir) = chat();
        chat.editor.insert("/settings");
        chat.key(Key::Enter, NONE);
        assert_eq!((chat.mode, chat.pick), (Mode::Picker, Pick::Settings));
        assert!(chat.editor.is_empty(), "the command cleared the box");
        let labels: Vec<String> = chat
            .picker
            .matches()
            .iter()
            .map(|i| i.label.clone())
            .collect();
        assert!(
            labels
                .iter()
                .any(|label| label.contains("compaction models")),
            "{labels:?}"
        );
        assert!(
            labels.iter().all(|label| !label.starts_with("/compaction")),
            "{labels:?}"
        );
        assert!(
            labels.iter().all(|label| !label.starts_with("/model")),
            "the model is not a setting: {labels:?}"
        );
        // Choosing it still gets to the compaction models.
        let at = chat
            .picker
            .matches()
            .iter()
            .position(|item| item.label.contains("compaction models"))
            .unwrap();
        chat.picker.select(at);
        chat.key(Key::Enter, NONE);
        // No catalog in a test dir, so the models list waits; the row ran.
        assert_eq!(chat.mode, Mode::Chat);
        let notice = chat.notice.clone().unwrap_or_default();
        assert!(notice.contains("model"), "the row ran: {notice:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_typed_command_runs_and_an_unknown_one_stays_text() {
        let (mut chat, dir) = chat();
        // Esc out of the menu keeps the slash, so the name can be typed out.
        chat.key(Key::Char('/'), NONE);
        chat.key(Key::Esc, NONE);
        typed(&mut chat, "help");
        assert_eq!(chat.editor.text(), "/help");
        chat.key(Key::Enter, NONE);
        assert_eq!(chat.pick, Pick::Help, "the command ran instead of sending");
        assert!(chat.editor.is_empty());

        // A path is not a command: it stays in the box for the model.
        assert!(!chat.run_slash("/usr/bin/env python"));
        assert!(!chat.run_slash("/nope"));
        assert!(chat.run_slash("/quit"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_palette_lists_sessions_too() {
        let (mut chat, dir) = chat();
        chat.dispatch(Action::Rename("refactor the parser".into()));
        chat.dispatch(Action::New);
        let other = chat.client.app().selected().unwrap().id;
        chat.key(Key::Char('p'), CTRL);
        typed(&mut chat, "parser");
        chat.key(Key::Enter, NONE);
        let shown = chat.client.app().selected().unwrap();
        assert_eq!(shown.title, "refactor the parser");
        assert_ne!(shown.id, other);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn del_then_y_deletes_the_highlighted_session() {
        let (mut chat, dir) = chat();
        chat.dispatch(Action::New);
        chat.dispatch(Action::New);
        let all = sessions(&chat);
        assert_eq!(all.len(), 3);
        let doomed = chat.client.app().selected().unwrap().id;
        chat.save_conversation(doomed, &[shroom_harness::ai::Message::user("x")]);

        chat.key(Key::Char('s'), CTRL);
        assert_eq!(chat.pick, Pick::Sessions);
        assert_eq!(chat.picker.selected(), Some(doomed));
        // Any key but y keeps it.
        chat.key(Key::Delete, NONE);
        assert_eq!(chat.confirm, Some(doomed));
        let frame = chat.frame(80, 20);
        assert!(frame.popup.unwrap().title.contains("? y / n"));
        chat.key(Key::Char('n'), NONE);
        assert_eq!(sessions(&chat).len(), 3, "kept");
        assert_eq!(chat.confirm, None);
        assert!(
            chat.picker.query.is_empty(),
            "the n was not typed into the filter"
        );

        chat.key(Key::Delete, NONE);
        chat.key(Key::Char('y'), NONE);
        assert_eq!(sessions(&chat).len(), 2, "deleted");
        assert!(!sessions(&chat).contains(&doomed));
        assert_eq!(chat.load_conversation(doomed), None, "its conversation too");
        assert_eq!(
            (chat.mode, chat.pick),
            (Mode::Picker, Pick::Sessions),
            "picker stays open"
        );
        assert_eq!(chat.picker.len(), 2);
        let shown = chat.client.app().selected().map(|doc| doc.id);
        assert_eq!(
            chat.picker.selected(),
            shown,
            "highlight = the session now shown"
        );

        // Deleting the last session leaves a fresh one, never none.
        chat.key(Key::Delete, NONE);
        chat.key(Key::Char('y'), NONE);
        chat.key(Key::Delete, NONE);
        chat.key(Key::Char('y'), NONE);
        assert_eq!(sessions(&chat).len(), 1);
        assert!(chat.client.app().selected().is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_list_opened_at_start_stays_open_and_shows_rows() {
        let (chat, dir) = chat();
        drop(chat);
        for i in 1..=12 {
            std::fs::write(
                dir.join(format!("{i}.json")),
                format!(r#"{{"id":{i},"title":"session {i}","body":"❯ hi\n"}}"#),
            )
            .unwrap();
        }
        let mut chat = Chat::open_in(dir.clone()).with_reduced_motion(true);
        chat.open_picker();
        let frame = chat.frame(120, 30);
        let popup = frame.popup.expect("open");
        assert_eq!(
            popup.window,
            super::PICKER_ROWS,
            "{} rows",
            popup.rows.len()
        );
        assert_eq!(popup.rows.len(), 1 + super::PICKER_ROWS);
        let frame = chat.frame(120, 30);
        assert!(frame.popup.is_some(), "still open on the next frame");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_wheel_scrolls_the_list_view_not_the_selection() {
        let (chat, dir) = chat();
        let mut chat = chat.with_reduced_motion(true);
        for i in 0..15 {
            chat.dispatch(Action::Append(format!("❯ question {i}\n")));
            chat.dispatch(Action::New);
        }
        chat.key(Key::Char('s'), CTRL);
        chat.picker.select(0);
        let frame = chat.frame(120, 30);
        let bar = frame
            .popup
            .as_ref()
            .and_then(|p| p.bar.clone())
            .expect("a scrollbar");
        assert_eq!(bar.thumb.start, 1, "at the top");
        let first = |chat: &mut Chat| -> String {
            let popup = chat.frame(120, 30).popup.unwrap();
            popup.rows[1].iter().map(|run| run.text.as_str()).collect()
        };
        let top_row = first(&mut chat);
        // One notch: the system's 3 lines.
        chat.wheel(-3.0);
        assert_eq!(chat.picker.index(), 0, "the selection stays put");
        assert_eq!(chat.picker.top(), 3, "the view moved 3 rows");
        assert_ne!(first(&mut chat), top_row, "different rows on top");
        for _ in 0..4 {
            chat.wheel(-0.25);
        }
        assert_eq!(chat.picker.top(), 4, "touchpad fractions add up");
        chat.wheel(-300.0);
        let frame = chat.frame(120, 30);
        let bar = frame.popup.unwrap().bar.unwrap();
        assert_eq!(bar.thumb.end, bar.rows.end, "thumb at the bottom");
        // A key brings the selection back into view, at the nearest edge.
        chat.key(Key::Down, NONE);
        chat.frame(120, 30);
        assert_eq!((chat.picker.index(), chat.picker.top()), (1, 1));
        chat.key(Key::Esc, NONE);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn model_rows_line_up_and_keep_their_marks() {
        use shroom_harness::ai::catalog::Entry;
        let entry = |name: &str, provider: &str, context: u64, vision: bool, thinks: bool| Entry {
            provider: provider.into(),
            provider_name: provider.into(),
            id: name.to_lowercase().replace(' ', "-"),
            name: name.into(),
            env: Vec::new(),
            api: None,
            efforts: if thinks {
                vec![shroom_harness::ai::Effort::High]
            } else {
                Vec::new()
            },
            context,
            output: 0,
            price: Some(shroom_harness::ai::Price {
                input: 0.15,
                output: 0.6,
                cache_read: 0.0,
                cache_write: 0.0,
            }),
            passback: false,
            vision,
        };
        let a = entry(
            "DeepSeek V4 Flash Vision Experimental",
            "deepseek",
            1_000_000,
            true,
            true,
        );
        let b = entry("GLM 5", "zai", 128_000, false, false);
        let compaction = vec![b.key()];
        let (labels, header) = super::model_labels(&[&a, &b], &compaction);
        use unicode_width::UnicodeWidthStr;
        assert_eq!(
            header.width(),
            labels[0].split_once('\t').unwrap().1.width(),
            "column names line up with the columns: {header:?}"
        );
        let hints: Vec<&str> = labels
            .iter()
            .map(|label| label.split_once('\t').unwrap().1)
            .collect();
        assert_eq!(
            hints[0].width(),
            hints[1].width(),
            "every column lines up: {hints:?}"
        );
        assert!(hints[0].contains("✻ ▣"), "{hints:?}");
        assert!(hints[1].contains("⟲1"), "{hints:?}");
        assert!(
            hints[0].contains("deepseek") && hints[0].contains("1M") && hints[1].contains("128k")
        );
        // In a menu narrower than the long name, the name gives way, the marks stay.
        let items: Vec<_> = labels
            .iter()
            .enumerate()
            .map(|(i, l)| (i, l.clone(), false))
            .collect();
        let popup = crate::popup::picker("models".into(), "", &items, 64, 2, 0);
        let row: String = popup.rows[1].iter().map(|run| run.text.as_str()).collect();
        assert!(row.contains('…') && row.contains("✻ ▣"), "{row:?}");
    }

    #[test]
    fn sessions_are_named_by_their_first_prompt_and_listed_newest_first() {
        let (mut chat, dir) = chat();
        let first = chat.client.app().selected().unwrap().id;
        chat.paste(
            "fix the login redirect loop after OAuth callback, it keeps bouncing between pages",
        );
        chat.key(Key::Enter, NONE);
        let name = chat.client.app().selected().unwrap().title.clone();
        assert!(name.starts_with("fix the login redirect loop"), "{name}");
        assert!(
            name.chars().count() <= 48 && name.ends_with('…'),
            "short, cut at a word: {name}"
        );

        // Stop the run (no key in tests) and wait until it has ended.
        chat.key(Key::Esc, NONE);
        idle(&mut chat);
        std::thread::sleep(std::time::Duration::from_millis(20));
        chat.key(Key::Char('n'), CTRL);
        chat.paste("add dark mode");
        chat.key(Key::Enter, NONE);
        chat.key(Key::Char('s'), CTRL);
        let labels: Vec<String> = chat
            .picker
            .matches()
            .iter()
            .map(|i| i.label.clone())
            .collect();
        assert!(
            labels[0].starts_with("add dark mode\t"),
            "newest first: {labels:?}"
        );
        assert!(labels[1].starts_with("fix the login"), "{labels:?}");
        assert!(
            labels.iter().all(|l| l.contains("1 turn")),
            "turn counts: {labels:?}"
        );
        assert!(
            labels.iter().all(|l| l.ends_with("now")),
            "when: {labels:?}"
        );
        assert!(
            labels
                .iter()
                .any(|l| l.contains("●") || l.contains("current")),
            "state shown: {labels:?}"
        );
        let hints: Vec<&str> = labels
            .iter()
            .map(|l| l.split_once('\t').unwrap().1)
            .collect();
        assert!(
            hints
                .windows(2)
                .all(|w| w[0].chars().count() == w[1].chars().count()),
            "columns line up: {hints:?}"
        );
        let _ = first;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn new_reuses_an_empty_session_and_restart_tidies() {
        let (mut chat, dir) = chat();
        let empty = chat.client.app().selected().unwrap().id;
        chat.key(Key::Char('n'), CTRL);
        assert_eq!(
            chat.client.app().selected().unwrap().id,
            empty,
            "still empty: no new one"
        );
        assert!(chat.notice.as_deref().is_some_and(|n| n.contains("empty")));
        assert_eq!(sessions(&chat).len(), 1);
        chat.paste("first question");
        chat.key(Key::Enter, NONE);
        chat.key(Key::Esc, NONE);
        idle(&mut chat);
        chat.key(Key::Char('n'), CTRL);
        chat.key(Key::Char('n'), CTRL);
        assert_eq!(sessions(&chat).len(), 2, "one empty session at most");
        drop(chat);
        // Reopening: the empty unnamed one is gone, the used one is kept,
        // and a fresh session opens instead of resuming it.
        let reopened = Chat::open_in(dir.clone());
        let docs = reopened.client.app().docs();
        let titles: Vec<_> = docs.iter().map(|d| d.title.clone()).collect();
        assert_eq!(docs.len(), 2, "{titles:?}");
        assert!(titles.iter().any(|t| t == "first question"), "{titles:?}");
        let shown = reopened.client.app().selected().unwrap();
        assert!(shown.body.trim().is_empty(), "starts fresh");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn resume_opens_the_last_used_session() {
        let (mut first, dir) = chat();
        first.paste("earlier question");
        first.key(Key::Enter, NONE);
        first.key(Key::Esc, NONE);
        idle(&mut first);
        drop(first);
        let resumed = Chat::open_in(dir.clone()).resumed();
        let docs = resumed.client.app().docs();
        assert_eq!(docs.len(), 1, "no leftover empty session");
        assert_eq!(
            resumed.client.app().selected().unwrap().title,
            "earlier question"
        );
        // Nothing to resume: stays on a fresh session.
        let _ = std::fs::remove_dir_all(&dir);
        let (empty, dir) = chat();
        drop(empty);
        let fresh = Chat::open_in(dir.clone()).resumed();
        assert!(
            fresh
                .client
                .app()
                .selected()
                .unwrap()
                .body
                .trim()
                .is_empty()
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_restart_opens_the_session_it_was_told_to() {
        let (mut first, dir) = chat();
        first.paste("earlier question");
        first.key(Key::Enter, NONE);
        first.key(Key::Esc, NONE);
        idle(&mut first);
        let id = first.session_id().unwrap();
        drop(first);
        let again = Chat::open_in(dir.clone()).session(id);
        assert_eq!(again.session_id(), Some(id));
        assert_eq!(
            again.client.app().selected().unwrap().title,
            "earlier question"
        );
        assert_eq!(again.client.app().docs().len(), 1, "the fresh one closes");
        // An id that is not on disk leaves the fresh session alone.
        let (fresh, other) = chat();
        drop(fresh);
        let missing = Chat::open_in(other.clone()).session(999_999);
        assert!(missing.session_id().is_some_and(|open| open != 999_999));
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(other);
    }

    #[test]
    fn a_session_is_settled_when_nothing_runs_or_is_typed() {
        let (mut chat, dir) = chat();
        assert!(chat.settled(), "nothing running, nothing typed");
        typed(&mut chat, "draft");
        assert!(!chat.settled(), "a draft would be lost");
        chat.key(Key::Char('c'), CTRL);
        assert!(chat.editor.is_empty());
        assert!(chat.settled(), "the box is empty again");
        chat.open_picker();
        assert!(!chat.settled(), "a list is open");
        chat.key(Key::Esc, NONE);
        assert!(chat.settled());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn old_untitled_sessions_get_names_on_start() {
        let (chat, dir) = chat();
        drop(chat);
        let body = format!("{}● an answer\n", crate::user_turn("why is the build slow"));
        std::fs::write(
            dir.join("7.json"),
            format!(
                r#"{{"id":7,"title":"untitled-7","body":{}}}"#,
                serde_json::to_string(&body).unwrap()
            ),
        )
        .unwrap();
        let three_days = std::time::SystemTime::now() - std::time::Duration::from_secs(3 * 86_400);
        std::fs::File::options()
            .write(true)
            .open(dir.join("7.json"))
            .unwrap()
            .set_modified(three_days)
            .unwrap();
        let mut chat = Chat::open_in(dir.clone());
        let doc = chat
            .client
            .app()
            .docs()
            .iter()
            .find(|d| d.id == 7)
            .unwrap()
            .clone();
        assert_eq!(doc.title, "why is the build slow");
        chat.key(Key::Char('s'), CTRL);
        let label = chat
            .picker
            .matches()
            .iter()
            .map(|m| m.label.clone())
            .find(|l| l.starts_with("why is the build slow"))
            .unwrap();
        assert!(label.ends_with("3d ago"), "naming it kept its age: {label}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rename_from_the_list_and_from_the_chat() {
        let (mut chat, dir) = chat();
        chat.paste("something long and boring");
        chat.key(Key::Enter, NONE);
        chat.key(Key::Esc, NONE);
        idle(&mut chat);
        chat.key(Key::Char('s'), CTRL);
        chat.key(Key::F(2), NONE);
        assert_eq!(chat.pick, super::Pick::Rename, "F2 renames in the list");
        assert_eq!(
            chat.picker.query, "something long and boring",
            "starts from the current name"
        );
        let frame = chat.frame(100, 24);
        assert_eq!(frame.popup.as_ref().unwrap().title, "rename session");
        chat.key(Key::Char('u'), CTRL);
        typed(&mut chat, "auth bug");
        chat.key(Key::Enter, NONE);
        assert_eq!(chat.client.app().selected().unwrap().title, "auth bug");
        assert_eq!(
            (chat.mode, chat.pick),
            (Mode::Picker, Pick::Sessions),
            "back in the list"
        );
        assert!(
            chat.picker.matches()[chat.picker.index()]
                .label
                .starts_with("auth bug")
        );
        chat.key(Key::Esc, NONE);
        // From the chat (F2, or ctrl+r); esc cancels.
        chat.key(Key::F(2), NONE);
        assert_eq!(chat.pick, super::Pick::Rename, "F2 renames from the chat");
        chat.key(Key::Esc, NONE);
        chat.key(Key::Char('r'), CTRL);
        typed(&mut chat, "!");
        chat.key(Key::Esc, NONE);
        assert_eq!(
            chat.client.app().selected().unwrap().title,
            "auth bug",
            "esc keeps the name"
        );
        assert_eq!(chat.mode, Mode::Chat);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_run_cut_off_by_a_crash_comes_back_after_a_restart() {
        use shroom_harness::ai::Message;
        let (mut chat, dir) = chat();
        chat.paste("port the renderer");
        // A run in flight, as `start_run` leaves it, without a model.
        chat.dispatch(Action::Append(crate::user_turn("port the renderer")));
        let doc = chat.viewed_doc();
        chat.live_doc = Some(doc);
        chat.live.extend(super::tests::sample());
        let messages = vec![
            Message::user("port the renderer"),
            Message::user("and carry on"),
        ];
        chat.checkpoint_run(messages.clone());
        // The power goes: no finish, nothing else written.
        drop(chat);
        let back = Chat::open_in(dir.clone());
        let body_of = |chat: &Chat| {
            chat.client
                .app()
                .docs()
                .iter()
                .find(|d| d.id == doc)
                .map(|d| d.body.clone())
                .unwrap_or_default()
        };
        let body = body_of(&back);
        assert!(body.contains("read config"), "the work is back: {body}");
        assert!(body.contains("Resolver is **3**."), "{body}");
        assert!(
            body.trim_end().ends_with("*(stopped)*"),
            "marked stopped, so enter continues: {body}"
        );
        assert_eq!(
            back.load_conversation(doc).map(|m| m.len()),
            Some(messages.len()),
            "the model's side of it too"
        );
        // Once: the side file is gone after it was put back.
        drop(back);
        let again = Chat::open_in(dir.clone());
        let body = body_of(&again);
        assert_eq!(body.matches("Resolver is **3**.").count(), 1, "{body}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_run_still_going_in_another_shroom_is_left_alone() {
        let mut other = std::process::Command::new("sh")
            // Two commands: a lone one would replace the shell, name and all.
            .args(["-c", "sleep 5; true", "shroom-other"])
            .spawn()
            .unwrap();
        let mine = super::Owner {
            pid: other.id(),
            boot: super::Owner::boot(),
        };
        // Between fork and exec /proc has no cmdline: wait for the child to
        // become the process the side file names.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !mine.running() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(mine.running(), "another shroom, this boot");
        let parsed = super::Owner::parse(&mine.line()).unwrap();
        assert!(parsed.running());
        let rebooted = super::Owner {
            boot: "another-boot".into(),
            ..parsed
        };
        assert!(!rebooted.running(), "a restart ended every run");
        assert!(
            !super::Owner::me().running(),
            "this process's runs are over"
        );
        let _ = other.kill();
        let _ = other.wait();
        assert!(
            !super::Owner::parse(&mine.line()).unwrap().running(),
            "it died"
        );
    }

    #[test]
    fn ctrl_w_asks_before_deleting() {
        let (mut chat, dir) = chat();
        chat.paste("keep me");
        chat.key(Key::Enter, NONE);
        chat.key(Key::Esc, NONE);
        idle(&mut chat);
        chat.key(Key::Char('w'), CTRL);
        assert_eq!((chat.mode, chat.pick), (Mode::Picker, Pick::Sessions));
        assert!(chat.confirm.is_some(), "asks first");
        chat.key(Key::Char('n'), NONE);
        assert_eq!(sessions(&chat).len(), 1, "kept");
        chat.key(Key::Esc, NONE);
        chat.key(Key::Char('w'), CTRL);
        chat.key(Key::Char('y'), NONE);
        assert!(
            chat.client
                .app()
                .docs()
                .iter()
                .all(|d| d.title != "keep me"),
            "deleted after y"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A plugin with one command: it declares `/demo` and answers it with a
    /// card. Its strings sit in its own memory, so it copies them out through
    /// the kernel, a byte at a time, as a PDK plugin would.
    const COMMANDS: &str = r#"

(module
  (import "extism:host/env" "alloc" (func $alloc (param i64) (result i64)))
  (import "extism:host/env" "store_u8" (func $store_u8 (param i64 i32)))
  (import "extism:host/env" "output_set" (func $output_set (param i64 i64)))
  (memory 2)
  (data (i32.const 1024) "[{\"name\":\"demo\",\"about\":\"Open a card\"}]\00")
  (data (i32.const 2048) "{\"title\":\"demo\",\"lines\":[\"hello from a plugin\"]}\00")
  (func $say (param $from i32) (result i32)
    (local $out i64) (local $i i32) (local $len i32)
    (block $end
      (loop $scan
        (br_if $end (i32.eqz (i32.load8_u (i32.add (local.get $from) (local.get $i)))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $scan)))
    (local.set $len (local.get $i))
    (local.set $out (call $alloc (i64.extend_i32_u (local.get $len))))
    (local.set $i (i32.const 0))
    (block $copied
      (loop $copy
        (br_if $copied (i32.ge_u (local.get $i) (local.get $len)))
        (call $store_u8
          (i64.add (local.get $out) (i64.extend_i32_u (local.get $i)))
          (i32.load8_u (i32.add (local.get $from) (local.get $i))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $copy)))
    (call $output_set (local.get $out) (i64.extend_i32_u (local.get $len)))
    (i32.const 0))
  (func (export "shroom_commands") (result i32) (call $say (i32.const 1024)))
  (func (export "shroom_command") (result i32) (call $say (i32.const 2048)))
)

"#;

    #[test]
    fn a_plugin_adds_a_command_that_opens_a_card() {
        let dir = std::env::temp_dir().join(format!("shroom-plugin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("extensions")).unwrap();
        let wasm = wat::parse_str(COMMANDS).unwrap();
        std::fs::write(dir.join("extensions/demo.wasm"), wasm).unwrap();
        let mut chat = Chat::open_in(dir.clone());

        // In the one menu, next to the built-in commands.
        chat.open_palette();
        assert!(
            chat.picker
                .matches()
                .iter()
                .any(|row| row.label.starts_with("/demo  Open a card")),
            "the plugin's command is in the menu"
        );
        chat.key(Key::Esc, NONE);

        // Typing it runs the plugin, and its card is what the frame draws.
        assert!(chat.run_slash("/demo"), "a command, not text");
        let dialog = chat.dialog.as_ref().expect("a card came back");
        assert_eq!(dialog.title, "demo");
        assert_eq!(dialog.lines, vec!["hello from a plugin".to_string()]);
        let frame = chat.frame(80, 24);
        assert!(frame.popup.is_some(), "the card is on screen");

        // esc closes it.
        chat.key(Key::Esc, NONE);
        assert!(chat.dialog.is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Same plugin plus a panel line (`shroom_panel`): the tally above the
    /// box. Clicking it must open the plugin's card, like typing its command.
    const PANEL_COMMANDS: &str = r#"

(module
  (import "extism:host/env" "alloc" (func $alloc (param i64) (result i64)))
  (import "extism:host/env" "store_u8" (func $store_u8 (param i64 i32)))
  (import "extism:host/env" "output_set" (func $output_set (param i64 i64)))
  (memory 2)
  (data (i32.const 1024) "[{\"name\":\"demo\",\"about\":\"Open a card\"}]\00")
  (data (i32.const 2048) "{\"title\":\"demo\",\"lines\":[\"hello from a plugin\"]}\00")
  (data (i32.const 3072) "{\"lines\":[\"1/3 done\"]}\00")
  (func $say (param $from i32) (result i32)
    (local $out i64) (local $i i32) (local $len i32)
    (block $end
      (loop $scan
        (br_if $end (i32.eqz (i32.load8_u (i32.add (local.get $from) (local.get $i)))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $scan)))
    (local.set $len (local.get $i))
    (local.set $out (call $alloc (i64.extend_i32_u (local.get $len))))
    (local.set $i (i32.const 0))
    (block $copied
      (loop $copy
        (br_if $copied (i32.ge_u (local.get $i) (local.get $len)))
        (call $store_u8
          (i64.add (local.get $out) (i64.extend_i32_u (local.get $i)))
          (i32.load8_u (i32.add (local.get $from) (local.get $i))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $copy)))
    (call $output_set (local.get $out) (i64.extend_i32_u (local.get $len)))
    (i32.const 0))
  (func (export "shroom_commands") (result i32) (call $say (i32.const 1024)))
  (func (export "shroom_command") (result i32) (call $say (i32.const 2048)))
  (func (export "shroom_panel") (result i32) (call $say (i32.const 3072)))
)

"#;

    #[test]
    fn clicking_a_panel_row_opens_the_plugins_card() {
        let dir = std::env::temp_dir().join(format!("shroom-panel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("extensions")).unwrap();
        std::fs::write(
            dir.join("extensions/demo.wasm"),
            wat::parse_str(PANEL_COMMANDS).unwrap(),
        )
        .unwrap();
        let mut chat = Chat::open_in(dir.clone());
        let frame = chat.frame(80, 24);
        let shown: Vec<String> = frame
            .rows
            .iter()
            .map(|row| row.iter().map(|run| run.text.as_str()).collect())
            .collect();
        assert!(
            shown.iter().any(|row| row.contains("1/3 done")),
            "the panel line is on screen: {shown:?}"
        );
        let row = frame.dock.start + 1;
        assert!(
            matches!(chat.hits.get(row), Some(Some(super::Hit::Panel(name))) if name == "demo"),
            "the panel row is clickable"
        );
        chat.click(row, chat.margin + 2, 1, NONE);
        let dialog = chat.dialog.as_ref().expect("the card opens");
        assert_eq!(dialog.title, "demo");
        assert_eq!(dialog.lines, vec!["hello from a plugin".to_string()]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_command_keeps_the_arguments_typed_after_its_name() {
        let dir = std::env::temp_dir().join(format!("shroom-slash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("extensions")).unwrap();
        std::fs::write(
            dir.join("extensions/demo.wasm"),
            wat::parse_str(COMMANDS).unwrap(),
        )
        .unwrap();
        let mut chat = Chat::open_in(dir.clone());
        // `/` opens the menu; the name filters it while the box holds the
        // line that is being typed.
        chat.key(Key::Char('/'), NONE);
        assert_eq!((chat.mode, chat.pick), (Mode::Picker, Pick::Commands));
        typed(&mut chat, "demo");
        assert_eq!(chat.editor.text(), "/demo", "the box holds what is typed");
        assert!(
            chat.picker
                .matches()
                .iter()
                .any(|row| row.label.starts_with("/demo")),
            "and the menu follows the name"
        );
        // A space starts the arguments: the menu goes, the line stays.
        typed(&mut chat, " finish the export");
        assert_eq!((chat.mode, chat.slash), (Mode::Chat, false));
        assert_eq!(chat.editor.text(), "/demo finish the export");
        // Enter runs the command with them, rather than sending the line.
        chat.key(Key::Enter, NONE);
        assert!(chat.dialog.is_some(), "the plugin ran, arguments and all");
        assert!(chat.editor.is_empty(), "and took the line with it");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_path_typed_after_a_slash_is_still_a_path() {
        let (mut chat, dir) = chat();
        typed(&mut chat, "/usr/bin/env");
        assert_eq!(chat.mode, Mode::Chat, "the menu gets out of the way");
        assert_eq!(chat.editor.text(), "/usr/bin/env", "the whole path");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn helpers() {
        use super::{ago, count_turns, is_default_title, short_title, title_from};
        assert!(
            is_default_title("untitled-12")
                && !is_default_title("untitled-")
                && !is_default_title("untitled notes")
        );
        let body = format!(
            "{}{}● a\n{}",
            crate::user_turn("one\ntwo"),
            crate::IMAGE,
            crate::user_turn("three")
        );
        assert_eq!(count_turns(&body), 2, "multi-line prompt is one turn");
        assert_eq!(
            title_from("  ", Some("shot.png")).as_deref(),
            Some("image: shot.png")
        );
        assert_eq!(
            title_from("\n  hello   world \n more", None).as_deref(),
            Some("hello world")
        );
        assert_eq!(short_title("aaaa bbbb cccc dddd", 12), "aaaa bbbb…");
        let now = std::time::SystemTime::now();
        let back = |secs| now - std::time::Duration::from_secs(secs);
        assert_eq!(ago(back(5), now), "now");
        assert_eq!(ago(back(300), now), "5m ago");
        assert_eq!(ago(back(7_200), now), "2h ago");
        assert_eq!(ago(back(90_000), now), "yesterday");
        assert_eq!(ago(back(3 * 86_400), now), "3d ago");
    }

    #[test]
    fn shift_tab_cycles_the_thinking_level_and_plain_tab_indents() {
        let (mut chat, dir) = chat();
        let before = chat.effort();
        let shift = Mods {
            shift: true,
            ..NONE
        };
        chat.key(Key::Tab, shift);
        assert_ne!(chat.effort(), before, "level changed");
        assert!(
            chat.notice
                .as_deref()
                .is_some_and(|n| n.contains("thinking"))
        );
        assert!(chat.editor.is_empty(), "nothing typed");
        chat.key(Key::Tab, NONE);
        assert_eq!(chat.editor.text(), "    ", "plain tab still indents");
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// Ultrawide: content is a centered column of COLUMN cells, clicks land on
/// what is drawn under them, narrow screens are untouched.
#[cfg(test)]
mod wide_tests {
    use super::{COLUMN, Chat, Key, Mode, Mods};
    use crate::layout::width;
    use shroom_core::Action;

    fn chat() -> (Chat, std::path::PathBuf) {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("shroom-wide-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut chat = Chat::open_in(dir.clone())
            .with_mouse()
            .with_reduced_motion(true);
        let long = "word ".repeat(200);
        chat.dispatch(Action::Append(format!("{long}\n")));
        (chat, dir)
    }

    fn text(row: &[crate::layout::Run]) -> String {
        row.iter().map(|run| run.text.as_str()).collect()
    }

    #[test]
    fn wide_screens_get_a_centered_reading_column() {
        let (mut chat, dir) = chat();
        let window = 320;
        let frame = chat.frame(window, 30);
        let margin = (window - COLUMN) / 2;
        for row in &frame.rows {
            assert!(width(row) <= margin + COLUMN, "never wider than the column");
            let line = text(row);
            if !line.trim().is_empty() {
                assert!(line.starts_with(&" ".repeat(margin)), "centered: {line:?}");
            }
        }
        // Prose wraps at the column, not at the window.
        let widest = frame
            .rows
            .iter()
            .map(|row| text(row).trim_end().chars().count())
            .max();
        assert!(widest.unwrap() <= margin + COLUMN);
        assert!(widest.unwrap() > margin + COLUMN - 15, "and fills it");
        // The status sits in the column too: session name at its right edge.
        let status = text(frame.rows.last().unwrap());
        assert!(status.trim_end().chars().count() <= margin + COLUMN);
        for bar in &frame.bars {
            assert_eq!(bar.col, margin + COLUMN - 1, "scrollbar beside the text");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_message_shows_its_clock_in_the_free_space_on_its_left() {
        let dir = std::env::temp_dir().join(format!("shroom-clock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut chat = Chat::open_in(dir.clone())
            .with_mouse()
            .with_reduced_motion(true);
        chat.dispatch(Action::Append(format!(
            "[2020-01-02 09:05:00]\n{user}show me the clock\n\n\
             [2020-01-02 09:07:30]\nthe answer is 42\n\n",
            user = crate::USER
        )));
        let window = COLUMN + 40;
        let margin = (window - COLUMN) / 2;
        let frame = chat.frame(window, 30);
        let row = |needle: &str| {
            let at = frame
                .rows
                .iter()
                .position(|row| text(row).contains(needle))
                .unwrap_or_else(|| panic!("{needle} on screen"));
            text(&frame.rows[at])
        };
        let prompt = row("show me the clock");
        let answer = row("the answer is 42");
        // Eight cells of time, two of air, then the column.
        let clock = margin - 8 - 2;
        for (line, at) in [(&prompt, "09:05:00"), (&answer, "09:07:30")] {
            assert_eq!(&line[clock..clock + 8], at, "by its message: {line:?}");
            assert_eq!(&line[clock + 8..margin], "  ", "clear of the text");
            assert!(
                line.chars().count() <= margin + COLUMN,
                "no wider: {line:?}"
            );
        }
        assert!(prompt[margin..].starts_with("> show me the clock"));
        assert!(answer[margin..].starts_with("● the answer is 42"));
        // A window only as wide as the column has no free space to put it in.
        let narrow = chat.frame(COLUMN, 30);
        assert!(
            narrow
                .rows
                .iter()
                .all(|row| !text(row).contains("09:05:00")),
            "no clock without room for it"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn narrow_screens_are_unchanged() {
        let (mut chat, dir) = chat();
        for window in [40, 80, COLUMN] {
            let frame = chat.frame(window, 24);
            assert!(frame.rows.iter().all(|row| width(row) <= window));
            assert!(
                !text(frame.rows.last().unwrap()).starts_with(' '),
                "no margin at {window}"
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn clicks_land_where_they_are_drawn() {
        let (mut chat, dir) = chat();
        let lines: String = (0..80).map(|i| format!("line {i}\n\n")).collect();
        chat.dispatch(Action::Append(lines));
        let window = 300;
        let rows = 24;
        let frame = chat.frame(window, rows);
        let margin = (window - COLUMN) / 2;
        // A click on a status hint presses its key.
        let status = text(frame.rows.last().unwrap());
        let at = status.find("ctrl+p").expect("hint shown");
        let col = status[..at].chars().count() + 1;
        chat.click(rows - 1, col, 1, Mods::default());
        assert_eq!(chat.mode, Mode::Picker, "ctrl+p hint opened the palette");
        chat.key(Key::Esc, Mods::default());

        // Clicking far right of the column is not the scrollbar.
        let before = chat.scroll;
        chat.click(2, window - 3, 1, Mods::default());
        assert!(!chat.scrubbing, "outside the column");
        chat.release();
        // The scrollbar beside the text is.
        chat.click(2, margin + COLUMN - 1, 1, Mods::default());
        assert!(chat.scrubbing);
        chat.release();
        assert!(chat.scroll >= before);
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// Attaching images: paste of file paths, @path, chips, backspace, and what
/// is sent and stored.
#[cfg(test)]
mod image_tests {
    use super::{Chat, Key, Mods, image_paths, mentioned_images};
    use std::time::Duration;

    fn setup() -> (Chat, std::path::PathBuf, std::path::PathBuf) {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("shroom-attach-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let png = dir.join("my shot.png");
        let mut bytes = Vec::new();
        ::image::DynamicImage::ImageRgb8(::image::RgbImage::new(12, 8))
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                ::image::ImageFormat::Png,
            )
            .unwrap();
        std::fs::write(&png, bytes).unwrap();
        (
            Chat::open_in(dir.join("data")).with_reduced_motion(true),
            dir,
            png,
        )
    }

    #[test]
    fn pasted_file_paths_and_uris_become_attachments_prose_stays_text() {
        let (_, dir, png) = setup();
        let plain = png.display().to_string();
        assert_eq!(image_paths(&plain), [png.clone()]);
        let uri = format!("file://{}", plain.replace(' ', "%20"));
        assert_eq!(
            image_paths(&uri),
            [png.clone()],
            "file:// URI, percent-encoded"
        );
        let quoted = format!("'{plain}'");
        assert_eq!(image_paths(&quoted), [png.clone()], "terminal-quoted drop");
        assert!(
            image_paths(&format!("look at {plain} please")).is_empty(),
            "prose stays text"
        );
        assert!(image_paths("/nonexistent/a.png").is_empty());
        assert!(image_paths(&dir.join("notes.txt").display().to_string()).is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn at_paths_name_images_relative_to_the_project() {
        let (_, dir, _) = setup();
        let found = mentioned_images("compare @my and @./missing.png, @notes.txt", &dir);
        assert!(
            found.is_empty(),
            "spaces end a word; missing and non-images skipped"
        );
        std::fs::copy(dir.join("my shot.png"), dir.join("ui.png")).unwrap();
        assert_eq!(
            mentioned_images("why does @ui.png overflow?", &dir),
            [dir.join("ui.png")]
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    const CTRL_MODS: Mods = Mods {
        ctrl: true,
        shift: false,
        alt: false,
    };

    #[test]
    fn a_pasted_image_goes_in_where_the_caret_is() {
        let (mut chat, dir, png) = setup();
        chat.paste("compare this");
        chat.attach_image(std::fs::read(&png).unwrap(), "clipboard");
        chat.paste("with that");
        chat.attach_file(png.clone());
        chat.paste("please");
        chat.settle_attachments(Duration::from_secs(5));
        assert_eq!(
            chat.editor.text(),
            "compare this [Image #1] with that [Image #2] please"
        );
        // The first token goes and the second is renumbered in what is sent.
        let at = chat.editor.text().find("[Image #1]").unwrap();
        chat.editor.move_to(at, false);
        chat.key(Key::Delete, Mods::default());
        assert_eq!(
            chat.editor.text(),
            "compare this  with that [Image #2] please"
        );
        assert_eq!(chat.attachments().len(), 1, "the image went with its token");
        chat.key(Key::Enter, Mods::default());
        let body = chat.client.app().selected().unwrap().body.clone();
        assert!(
            body.contains("❯ compare this  with that [Image #1] please"),
            "{body}"
        );
        let lines: Vec<String> = body.lines().map(String::from).collect();
        let rebuilt = super::history(&lines);
        let shape: Vec<&str> = rebuilt[0]
            .content
            .iter()
            .map(|c| match c {
                shroom_harness::ai::Content::Text { .. } => "text",
                shroom_harness::ai::Content::Image(_) => "image",
                _ => "other",
            })
            .collect();
        assert_eq!(
            shape,
            ["text", "image", "text"],
            "the image sits in the text"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn attach_show_remove_and_send() {
        let (mut chat, dir, png) = setup();
        chat.paste(&png.display().to_string());
        chat.settle_attachments(Duration::from_secs(5));
        assert_eq!(chat.attachments().len(), 1, "{:?}", chat.notice);
        assert_eq!(chat.editor.text(), "[Image #1] ", "its token, not the path");
        let frame = chat.frame(80, 20);
        let text: Vec<String> = frame
            .rows
            .iter()
            .map(|r| r.iter().map(|run| run.text.as_str()).collect())
            .collect();
        assert!(
            text.iter().any(|row| row.contains("▣ #1 my shot.png 12×8")),
            "chip shown: {text:?}"
        );

        chat.key(Key::Backspace, Mods::default());
        chat.key(Key::Backspace, Mods::default());
        assert!(
            chat.attachments().is_empty() && chat.editor.is_empty(),
            "backspace takes the token, and the image, whole"
        );
        chat.key(Key::Char('z'), CTRL_MODS);
        assert_eq!(chat.attachments().len(), 1, "undo brings it back");
        chat.editor = super::Editor::default();

        chat.attach_image(std::fs::read(&png).unwrap(), "clipboard");
        chat.settle_attachments(Duration::from_secs(5));
        assert_eq!(chat.attachments()[0].name, "clipboard");
        let pasted = chat.attachments()[0].clone();
        let file = pasted
            .file
            .clone()
            .expect("a pasted image is kept in the image store");
        assert_eq!(
            std::fs::read(&file).unwrap(),
            std::fs::read(&png).unwrap(),
            "the original is saved as a file"
        );
        assert!(
            chat.app.keys_with_prefix("image/").unwrap().is_empty(),
            "not in the app map"
        );
        assert!(
            pasted
                .label(1)
                .contains(&format!("saved as {}", file.display())),
            "and is told where"
        );
        chat.paste("what is this?");
        // DEEPSEEK_API_KEY is unset in tests: the job still starts and records the turn.
        chat.key(Key::Enter, Mods::default());
        assert!(chat.attachments().is_empty(), "sent with the prompt");
        let body = chat.client.app().selected().unwrap().body.clone();
        assert!(body.contains("❯ [Image #1] what is this?"), "{body}");
        assert!(body.contains("▣ clipboard\t12×8\timage/png\t"), "{body}");
        // The transcript rebuilds the image after a restart.
        let lines: Vec<String> = body.lines().map(String::from).collect();
        let rebuilt = super::history(&lines);
        assert!(
            rebuilt[0]
                .content
                .iter()
                .any(|c| matches!(c, shroom_harness::ai::Content::Image(i) if i.name == "clipboard" && i.file.is_some()))
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn sent_images_preview_in_the_transcript_and_open_on_click() {
        let (chat, dir, png) = setup();
        let mut chat = chat.with_mouse();
        // A taller image than the 12×8 default, so the preview has rows.
        let tall = dir.join("tall.png");
        let mut bytes = Vec::new();
        ::image::DynamicImage::ImageRgb8(::image::RgbImage::from_pixel(
            300,
            200,
            ::image::Rgb([200, 30, 30]),
        ))
        .write_to(
            &mut std::io::Cursor::new(&mut bytes),
            ::image::ImageFormat::Png,
        )
        .unwrap();
        std::fs::write(&tall, bytes).unwrap();
        let _ = png;
        chat.paste(&tall.display().to_string());
        chat.settle_attachments(Duration::from_secs(5));
        let image = chat.attachments()[0].clone();
        chat.paste("look");
        chat.key(Key::Enter, Mods::default());
        let (cols, rows) = crate::thumbs::size(image.width, image.height, 70);
        crate::thumbs::wait(&image.path, cols, rows, Duration::from_secs(5)).expect("preview made");
        chat.poll();
        let frame = chat.frame(80, 30);
        assert_eq!(frame.pictures.len(), 1, "one picture on screen");
        let shown = &frame.pictures[0];
        assert_eq!((shown.picture.cols, shown.picture.rows), (cols, rows));
        let cells = &frame.rows[shown.picture.row];
        assert!(
            cells.iter().any(|run| run.text.starts_with('▀')),
            "half blocks under it"
        );
        assert!(matches!(
            chat.click(shown.picture.row, shown.picture.col + 1, 1, Mods::default()),
            super::Outcome::Open(_)
        ));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn images_the_agent_reads_show_under_its_program() {
        use shroom_harness::engine::Update;
        let (mut chat, dir, png) = setup();
        let image = shroom_harness::ai::image::prepare_file(&png, &dir.join("store")).unwrap();
        chat.apply(Update::Program {
            title: "Read the image file".into(),
        });
        chat.apply(Update::Shown(vec![image]));
        let tail = super::serialize(&chat.live);
        let lines: Vec<&str> = tail.lines().collect();
        assert!(lines[0].starts_with("⏵ Read the image file"), "{tail}");
        assert!(
            lines[1].starts_with("▣ ") && lines[1].contains("my shot.png\t12×8"),
            "under its program: {tail}"
        );
        // Stored with the answer, so it stays in the transcript and previews.
        let laid = crate::layout::turn_rows(
            &crate::answer_lines(&tail),
            80,
            None,
            crate::layout::Fold::all(),
            false,
        );
        let texts: Vec<String> = laid
            .rows
            .iter()
            .map(|r| r.iter().map(|run| run.text.as_str()).collect())
            .collect();
        assert!(
            texts[1].contains("▣ my shot.png"),
            "no gap between program and image: {texts:?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_bad_file_says_why() {
        let (mut chat, dir, _) = setup();
        let bad = dir.join("broken.png");
        std::fs::write(&bad, b"not really a png").unwrap();
        chat.paste(&bad.display().to_string());
        chat.settle_attachments(Duration::from_secs(5));
        assert!(chat.attachments().is_empty());
        let notice = chat.notice.clone().unwrap_or_default();
        assert!(
            notice.contains("broken.png") && notice.contains("not an image"),
            "{notice}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// The terminal niceties: clickable starters and status controls, list
/// paging, prompt recall, passing notices.
#[cfg(test)]
mod ux_tests {
    use super::{Chat, Hit, Key, Mode, Mods, PICKER_ROWS};
    use shroom_core::Action;

    const CTRL: Mods = Mods {
        ctrl: true,
        shift: false,
        alt: false,
    };
    const ALT: Mods = Mods {
        ctrl: false,
        shift: false,
        alt: true,
    };

    fn chat() -> (Chat, std::path::PathBuf) {
        let (chat, dir) = super::motion_tests::chat_in_dir();
        (chat.with_mouse().with_reduced_motion(true), dir)
    }

    fn text(row: &[crate::layout::Run]) -> String {
        row.iter().map(|run| run.text.as_str()).collect()
    }

    #[test]
    fn clicking_a_welcome_starter_puts_it_in_the_prompt() {
        let (mut chat, dir) = chat();
        let frame = chat.frame(80, 24);
        let rows: Vec<String> = frame.rows.iter().map(|row| text(row)).collect();
        let at = rows
            .iter()
            .position(|row| row.contains("Find and fix a failing test"))
            .expect("the starter is on screen");
        let col = rows[at].find("Find").unwrap();
        assert!(chat.hover_row(at, col), "it lights up under the pointer");
        chat.click(at, col, 1, Mods::default());
        assert_eq!(chat.editor.text(), "Find and fix a failing test");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_status_right_side_is_separate_controls() {
        let (mut chat, dir) = chat();
        chat.dispatch(Action::Append("hello\n".into()));
        let frame = chat.frame(100, 24);
        let line = text(&frame.rows[frame.info]);
        let Some(Some(Hit::Zones(zones))) = chat.hits.get(frame.info).cloned() else {
            panic!("the info row has zones: {line:?}");
        };
        // The right side's, after any hint with the same key.
        let zone = |want: char| {
            zones
                .iter()
                .rfind(|(_, key, mods)| *key == Key::Char(want) && *mods == CTRL)
                .map(|(range, ..)| range.clone())
        };
        let session = zone('s').expect("session zone");
        let model = zone('l').expect("model zone");
        assert!(session.end <= model.start, "{session:?} {model:?}");
        // Zones count from the content column.
        let cells: String = line
            .chars()
            .skip(chat.margin + model.start)
            .take(model.len())
            .collect();
        assert_eq!(cells, "deepseek-flash", "in {line:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn picker_pages_jumps_and_clears() {
        let (mut chat, dir) = chat();
        chat.open_palette();
        assert_eq!(chat.mode, Mode::Picker);
        let len = chat.picker.len();
        assert!(len > 2 * PICKER_ROWS, "the palette is long: {len}");
        let none = Mods::default();
        chat.key(Key::PageDown, none);
        assert_eq!(chat.picker.index(), PICKER_ROWS);
        chat.key(Key::End, none);
        assert_eq!(chat.picker.index(), len - 1);
        chat.key(Key::PageUp, none);
        assert_eq!(chat.picker.index(), len - 1 - PICKER_ROWS);
        chat.key(Key::Home, none);
        assert_eq!(chat.picker.index(), 0);
        chat.key(Key::Char('z'), none);
        chat.key(Key::Char('q'), none);
        assert_eq!(chat.picker.query, "zq");
        chat.key(Key::Char('u'), CTRL);
        assert!(chat.picker.query.is_empty());
        assert_eq!(chat.picker.len(), len);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn ctrl_j_is_a_newline_and_alt_up_recalls_prompts() {
        let (mut chat, dir) = chat();
        chat.dispatch(Action::Append(format!(
            "{}one\n\n{}two\n\n",
            crate::user_turn("first"),
            crate::user_turn("second")
        )));
        chat.key(Key::Char('a'), Mods::default());
        chat.key(Key::Char('j'), CTRL);
        chat.key(Key::Char('b'), Mods::default());
        assert_eq!(chat.editor.text(), "a\nb");
        chat.key(Key::Up, ALT);
        assert_eq!(chat.editor.text(), "second");
        chat.key(Key::Up, ALT);
        assert_eq!(chat.editor.text(), "first");
        chat.key(Key::Up, ALT);
        assert_eq!(chat.editor.text(), "first", "stays on the oldest");
        chat.key(Key::Down, ALT);
        assert_eq!(chat.editor.text(), "second");
        chat.key(Key::Down, ALT);
        assert_eq!(chat.editor.text(), "a\nb", "past the newest: the draft");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn passing_notices_go_and_updates_stay() {
        let (mut chat, dir) = chat();
        let start = std::time::Instant::now();
        let at = |secs| start + std::time::Duration::from_secs(secs);
        chat.notice = Some("✓ copied".into());
        assert!(!chat.expire_notice(start), "starts its clock");
        assert!(!chat.expire_notice(at(1)));
        assert!(chat.expire_notice(at(4)));
        assert!(chat.notice.is_none());
        chat.notice = Some("something went wrong".into());
        chat.expire_notice(start);
        assert!(!chat.expire_notice(at(4)));
        assert!(chat.expire_notice(at(9)));
        chat.notice = Some("update ready · restarting when idle".into());
        chat.expire_notice(start);
        assert!(!chat.expire_notice(at(60)));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn prompts_come_back_whole_and_in_order() {
        let body = format!(
            "{}an answer\n\n{}",
            crate::user_turn("one\ntwo lines"),
            crate::user_turn("three")
        );
        let lines: Vec<String> = body.lines().map(String::from).collect();
        assert_eq!(crate::prompts(&lines), vec!["one\ntwo lines", "three"]);
    }

    #[test]
    fn the_terminal_input_bar_is_one_surface_field() {
        let (mut chat, dir) = chat();
        chat.paste("one\ntwo");
        let frame = chat.frame(100, 24);
        assert!(frame.composer.len() >= 2, "the prompt wraps");
        for at in frame.composer.clone() {
            let visible =
                crate::layout::slice(&frame.rows[at], frame.column.start..frame.column.end);
            assert_eq!(
                crate::layout::width(&visible),
                frame.column.len(),
                "the input bar fills the column"
            );
            for run in visible.iter().filter(|run| !run.text.is_empty()) {
                assert!(
                    run.paint.bg == Some(crate::NIGHT.surface)
                        || run.paint == crate::layout::CARET
                        || run.paint == crate::layout::SELECT,
                    "the whole row sits on the input surface: {run:?}"
                );
            }
        }
        let marker = frame.rows[frame.composer.start]
            .iter()
            .find(|run| run.text.starts_with("> "))
            .expect("the prompt marker");
        assert_eq!(marker.paint.fg, crate::layout::ACCENT.fg);
        assert_eq!(marker.paint.bg, Some(crate::NIGHT.surface));

        // Pixel clients draw their own Material card instead of painting the
        // grid band.
        let (pixels, dir2) = super::motion_tests::chat_in_dir();
        let mut pixels = pixels.with_pixels();
        pixels.paste("one");
        let frame = pixels.frame(100, 24);
        let text_run = frame.rows[frame.composer.start]
            .iter()
            .find(|run| run.text.contains("one"))
            .expect("typed text");
        assert!(text_run.paint.bg.is_none(), "the window keeps its card");
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(dir2);
    }

    #[test]
    fn footer_hints_put_keys_before_actions() {
        let (mut chat, dir) = chat();
        let frame = chat.frame(100, 24);
        let row = &frame.rows[frame.status];
        let key = row
            .iter()
            .find(|run| run.text == "ctrl+p")
            .expect("the key chord is its own run");
        assert!(key.paint.bold);
        assert_eq!(key.paint.fg, crate::NIGHT.text);
        let action = row
            .iter()
            .find(|run| run.text.trim() == "commands")
            .expect("the action is its own run");
        assert!(!action.paint.bold);
        assert_eq!(action.paint.fg, crate::NIGHT.dim);
        assert!(
            row.iter()
                .any(|run| run.text == " · " && run.paint.fg == crate::NIGHT.muted),
            "separators recede: {row:?}"
        );
        let Some(Some(Hit::Zones(zones))) = chat.hits.get(frame.status).cloned() else {
            panic!("the hints stay clickable");
        };
        assert!(
            zones
                .iter()
                .any(|(_, key, mods)| *key == Key::Char('p') && *mods == CTRL),
            "the whole hint still binds: {zones:?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_info_row_ranks_the_session_above_metadata() {
        let (mut chat, dir) = chat();
        chat.dispatch(Action::Append("hello\n".into()));
        let frame = chat.frame(100, 24);
        let row = &frame.rows[frame.info];
        let session = row
            .iter()
            .find(|run| run.text.contains("untitled-1"))
            .expect("the session name");
        let model = row
            .iter()
            .find(|run| run.text.contains("deepseek-flash"))
            .expect("the model");
        assert!(session.paint.bold);
        assert_eq!(session.paint.fg, crate::NIGHT.dim);
        assert!(!model.paint.bold);
        assert_eq!(model.paint.fg, crate::NIGHT.muted);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_running_answer_turns_the_empty_prompt_into_steering() {
        let (mut chat, dir) = chat();
        let prompt = |chat: &mut Chat| {
            let frame = chat.frame(100, 24);
            text(&frame.rows[frame.composer.start])
        };
        assert!(prompt(&mut chat).contains(super::PLACEHOLDER));
        chat.clock.start();
        assert!(prompt(&mut chat).contains(super::STEER_PLACEHOLDER));
        chat.clock.finish();
        assert!(prompt(&mut chat).contains(super::PLACEHOLDER));
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[cfg(test)]
mod editing_key_tests {
    use super::{Key, Mods, Outcome};

    fn mods(ctrl: bool, shift: bool, alt: bool) -> Mods {
        Mods { ctrl, shift, alt }
    }

    fn typed(text: &str) -> super::Chat {
        let (mut chat, _dir) = super::motion_tests::chat_in_dir();
        chat.paste(text);
        chat
    }

    #[test]
    fn ctrl_shift_c_copies_however_it_is_reported() {
        for (key, flags) in [
            (Key::Char('c'), mods(true, true, false)),
            (Key::Char('C'), mods(true, true, false)),
            (Key::Char('C'), mods(true, false, false)),
            (Key::Insert, mods(true, false, false)),
        ] {
            let mut chat = typed("hello world");
            chat.key(Key::Left, mods(true, true, false));
            let outcome = chat.key(key, flags);
            assert_eq!(outcome, Outcome::Copy("world".into()), "{key:?} {flags:?}");
            assert_eq!(chat.editor.text(), "hello world", "the text stays");
        }
    }

    #[test]
    fn ctrl_shift_c_without_a_selection_neither_clears_nor_quits() {
        let mut chat = typed("draft");
        let shift_c = mods(true, true, false);
        assert_eq!(chat.key(Key::Char('c'), shift_c), Outcome::Redraw);
        assert_eq!(chat.key(Key::Char('C'), shift_c), Outcome::Redraw);
        assert_eq!(chat.editor.text(), "draft");
    }

    #[test]
    fn ctrl_c_still_copies_a_selection() {
        let mut chat = typed("one two");
        chat.key(Key::Left, mods(true, true, false));
        assert_eq!(
            chat.key(Key::Char('c'), mods(true, false, false)),
            Outcome::Copy("two".into())
        );
    }

    #[test]
    fn word_motions_and_selections() {
        let mut chat = typed("alpha beta gamma");
        let ctrl = mods(true, false, false);
        chat.key(Key::Left, ctrl);
        chat.key(Key::Left, ctrl);
        assert_eq!(chat.editor.cursor(), 6, "at beta");
        chat.key(Key::Right, mods(true, true, false));
        assert_eq!(chat.editor.selected(), Some("beta"));
        chat.key(Key::Right, mods(false, true, false));
        assert_eq!(chat.editor.selected(), Some("beta "));
        chat.key(Key::Home, mods(false, true, false));
        assert_eq!(
            chat.editor.selected(),
            Some("alpha "),
            "back past the anchor"
        );
        chat.key(Key::End, mods(true, true, false));
        assert_eq!(
            chat.editor.selected(),
            Some("beta gamma"),
            "the anchor stays"
        );
        // alt+b / alt+f, as macOS terminals send option+←/→.
        chat.key(Key::End, mods(false, false, false));
        chat.key(Key::Char('b'), mods(false, false, true));
        assert_eq!(chat.editor.cursor(), 11);
        chat.key(Key::Char('B'), mods(false, true, true));
        assert_eq!(chat.editor.selected(), Some("beta "));
    }

    #[test]
    fn shift_up_and_down_select_lines() {
        let mut chat = typed("one\ntwo");
        chat.key(Key::Up, mods(false, true, false));
        assert_eq!(chat.editor.selected(), Some("\ntwo"));
        chat.key(Key::Up, mods(false, true, false));
        assert_eq!(
            chat.editor.selected(),
            Some("one\ntwo"),
            "first line: to the start"
        );
        chat.key(Key::Down, mods(false, true, false));
        assert_eq!(
            chat.editor.selected(),
            Some("two"),
            "column 0 of the line below"
        );
    }

    #[test]
    fn word_deletes_and_shift_delete_cuts() {
        let mut chat = typed("alpha beta gamma");
        chat.key(Key::Backspace, mods(true, false, false));
        assert_eq!(chat.editor.text(), "alpha beta ");
        chat.key(Key::Char('h'), mods(true, false, false));
        assert_eq!(chat.editor.text(), "alpha ", "^H is ctrl+backspace");
        chat.key(Key::Home, mods(false, false, false));
        chat.key(Key::Delete, mods(true, false, false));
        assert_eq!(chat.editor.text(), " ");
        let mut chat = typed("alpha beta");
        chat.key(Key::Home, mods(false, false, false));
        chat.key(Key::Char('d'), mods(false, false, true));
        assert_eq!(chat.editor.text(), " beta", "alt+d");
        chat.key(Key::End, mods(false, false, false));
        chat.key(Key::Left, mods(true, true, false));
        assert_eq!(
            chat.key(Key::Delete, mods(false, true, false)),
            Outcome::Copy("beta".into())
        );
        assert_eq!(chat.editor.text(), " ");
        chat.key(Key::Home, mods(false, false, false));
        chat.key(Key::Delete, mods(false, true, false));
        assert_eq!(chat.editor.text(), "", "no selection: a plain delete");
    }

    #[test]
    fn ctrl_shift_z_redoes_however_it_is_reported() {
        for (key, flags) in [
            (Key::Char('z'), mods(true, true, false)),
            (Key::Char('Z'), mods(true, true, false)),
            (Key::Char('Z'), mods(true, false, false)),
        ] {
            let mut chat = typed("abc");
            chat.key(Key::Backspace, mods(false, false, false));
            chat.key(Key::Char('z'), mods(true, false, false));
            assert_eq!(chat.editor.text(), "abc");
            chat.key(key, flags);
            assert_eq!(chat.editor.text(), "ab", "{key:?} {flags:?}");
        }
    }

    #[test]
    fn ctrl_backspace_in_a_list_filter_drops_a_word() {
        let mut chat = typed("");
        chat.key(Key::Char('s'), mods(true, false, false));
        for c in "foo bar".chars() {
            chat.key(Key::Char(c), mods(false, false, false));
        }
        chat.key(Key::Backspace, mods(true, false, false));
        assert_eq!(chat.picker.query, "foo ");
    }
}

#[cfg(test)]
mod mesh {
    use super::*;
    use std::time::{Duration, Instant};

    pub(super) fn free_port() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    }

    /// Both apps' frames, over and over, until `done` or the wait runs out.
    pub(super) fn settle(a: &mut Chat, b: &mut Chat, done: impl Fn(&Chat, &Chat) -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            a.poll();
            b.poll();
            if done(a, b) {
                return true;
            }
            if Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    pub(super) fn titled(chat: &Chat, title: &str) -> Option<DocId> {
        chat.client
            .app()
            .docs()
            .iter()
            .find(|doc| doc.title == title)
            .map(|doc| doc.id)
    }

    fn body(chat: &Chat, doc: DocId) -> String {
        chat.document(doc)
            .map(|doc| doc.body.clone())
            .unwrap_or_default()
    }

    /// Two apps, one node, one session: what one writes the other reads —
    /// its transcript, its title, its conversation — and writes back.
    #[test]
    fn a_session_in_one_app_is_the_same_session_in_the_other() {
        let root = std::env::temp_dir().join(format!("shroom-mesh-chat-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (here, there) = (root.join("here"), root.join("there"));
        std::fs::create_dir_all(&here).unwrap();
        std::fs::create_dir_all(&there).unwrap();
        // One serves, the other joins the same node; tests inject the
        // loopback location in place of Tailscale discovery.
        let port = free_port();
        let addr: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        let mut a = Chat::open_in(here.clone());
        a.test_mesh = Some(shroom_mesh::Where::Serve(
            addr,
            here.join("mycelium").join("mesh"),
        ));
        let mut b = Chat::open_in(there.clone());
        b.test_mesh = Some(shroom_mesh::Where::Join(addr));
        a.poll();
        b.poll();

        // What a writes, b first learns of as a session...
        let doc = a.viewed_doc();
        a.dispatch(Action::Rename("first session".into()));
        a.dispatch(Action::Append("what is here?\n\n".into()));
        assert!(
            settle(&mut a, &mut b, |_, b| titled(b, "first session").is_some()),
            "the session never arrived"
        );
        let shared = titled(&b, "first session").unwrap();
        assert_ne!(shared, doc, "a document of its own, not a copy of ours");
        assert!(
            settle(&mut a, &mut b, |_, b| body(b, shared)
                == "what is here?\n\n"),
            "its transcript did not follow: {:?}",
            body(&b, shared)
        );

        // ...then, word by word.
        a.dispatch(Action::Append("an answer.\n\n".into()));
        assert!(
            settle(&mut a, &mut b, |_, b| body(b, shared)
                == "what is here?\n\nan answer.\n\n"),
            "an append did not follow: {:?}",
            body(&b, shared)
        );

        // The conversation the model sees is the same on both sides.
        let messages = vec![Message::user("what is here?")];
        a.save_conversation(doc, &messages);
        assert!(
            settle(&mut a, &mut b, |_, b| b.load_conversation(shared).as_ref()
                == Some(&messages)),
            "the conversation did not follow: {:?}",
            b.load_conversation(shared)
        );

        // And back the other way: b answers in the same session.
        b.dispatch(Action::Select(shared));
        b.dispatch(Action::Append("an answer from there.\n\n".into()));
        assert!(
            settle(&mut a, &mut b, |a, _| body(a, doc)
                .ends_with("an answer from there.\n\n")),
            "the answer did not come back: {:?}",
            body(&a, doc)
        );

        // A rewind cuts both, not just the one that rewound.
        b.dispatch(Action::Truncate(0));
        assert!(
            settle(&mut a, &mut b, |a, _| body(a, doc).is_empty()),
            "a rewind did not reach the other app: {:?}",
            body(&a, doc)
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn two_apps_resuming_the_same_session_stay_in_step() {
        let root = std::env::temp_dir().join(format!("shroom-mesh-samedir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let port = free_port();
        let addr: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        let shared_doc;
        {
            let mut seed = Chat::open_in(root.clone());
            let doc = seed.viewed_doc();
            seed.dispatch(Action::Rename("shared session".into()));
            seed.dispatch(Action::Append("what is here?\n\nan answer.\n\n".into()));
            seed.poll();
            seed.flush_writes_for(doc);
            std::thread::sleep(std::time::Duration::from_millis(300));
            shared_doc = doc;
        }
        // Both apps open the same session out of the same data directory:
        // they have the same document and the same shared key.
        let mut a = Chat::open_in(root.clone()).session(shared_doc);
        a.test_mesh = Some(shroom_mesh::Where::Serve(
            addr,
            root.join("mycelium").join("mesh"),
        ));
        let mut b = Chat::open_in(root.clone()).session(shared_doc);
        b.test_mesh = Some(shroom_mesh::Where::Join(addr));
        a.poll();
        // A writes before B's startup body reaches the mesh: B's old copy
        // must not roll A's new text back.
        a.dispatch(Action::Append("hello from a\n\n".into()));
        b.poll();
        let expected = "what is here?\n\nan answer.\n\nhello from a\n\n";
        assert!(
            settle(&mut a, &mut b, |a, b| body(a, shared_doc) == expected
                && body(b, shared_doc) == expected),
            "startup copies did not converge: a={:?} b={:?}",
            body(&a, shared_doc),
            body(&b, shared_doc)
        );
        // And live text goes both ways afterwards.
        b.dispatch(Action::Append("reply from b\n\n".into()));
        assert!(
            settle(&mut a, &mut b, |a, _| body(a, shared_doc)
                .ends_with("reply from b\n\n")),
            "reply from b did not reach a: {:?}",
            body(&a, shared_doc)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn two_apps_see_live_thinking_and_tool_calls_before_the_run_ends() {
        let root = std::env::temp_dir().join(format!("shroom-mesh-live-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let port = free_port();
        let addr: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        let shared_doc;
        {
            let mut seed = Chat::open_in(root.clone());
            let doc = seed.viewed_doc();
            seed.dispatch(Action::Rename("live session".into()));
            seed.dispatch(Action::Append("what is here?\n\n".into()));
            seed.poll();
            seed.flush_writes_for(doc);
            std::thread::sleep(std::time::Duration::from_millis(300));
            shared_doc = doc;
        }
        let mut a = Chat::open_in(root.clone()).session(shared_doc);
        a.test_mesh = Some(shroom_mesh::Where::Serve(
            addr,
            root.join("mycelium").join("mesh"),
        ));
        let mut b = Chat::open_in(root.clone()).session(shared_doc);
        b.test_mesh = Some(shroom_mesh::Where::Join(addr));
        a.poll();
        b.poll();
        // Make sure the session's key and the live subscription are in place.
        a.dispatch(Action::Append("ready\n\n".into()));
        assert!(
            settle(&mut a, &mut b, |_, b| body(b, shared_doc)
                .ends_with("ready\n\n")),
            "session did not settle before the live test"
        );

        // A run is streaming: thinking first, then a running tool call.
        a.live_doc = Some(shared_doc);
        a.live = vec![
            Segment::Thinking("looking at the files".into()),
            Segment::Program {
                title: "read config".into(),
                calls: vec![(
                    shroom_harness::js::Call {
                        id: 7,
                        running: true,
                        verb: "read".into(),
                        target: "Cargo.toml".into(),
                        info: "running".into(),
                        ok: false,
                        output: String::new(),
                    },
                    std::time::Instant::now(),
                )],
                summary: None,
            },
        ];
        a.live_version = a.live_version.wrapping_add(1);
        assert!(
            settle(&mut a, &mut b, |_, b| {
                b.remote_live.get(&shared_doc).is_some_and(|(text, _)| {
                    text.contains("looking at the files")
                        && text.contains("Cargo.toml")
                        && text.contains("running")
                })
            }),
            "live thinking/tool call did not reach the other window: {:?}",
            b.remote_live.get(&shared_doc)
        );

        // More thinking arrives while the run is still in flight.
        a.live[0] = Segment::Thinking("looking at the files\nnext line".into());
        a.live_version = a.live_version.wrapping_add(1);
        assert!(
            settle(&mut a, &mut b, |_, b| {
                b.remote_live
                    .get(&shared_doc)
                    .is_some_and(|(text, _)| text.contains("next line"))
            }),
            "live thinking update did not stream: {:?}",
            b.remote_live.get(&shared_doc)
        );

        // Ending the run clears the ephemeral tail on the other window.
        a.live_doc = None;
        a.live.clear();
        a.live_version = a.live_version.wrapping_add(1);
        assert!(
            settle(&mut a, &mut b, |_, b| !b
                .remote_live
                .contains_key(&shared_doc)),
            "live tail stayed after the run ended: {:?}",
            b.remote_live.get(&shared_doc)
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod workdir {
    use super::mesh::{free_port, settle, titled};
    use super::*;
    use shroom_core::Hooks;

    const DEMO_PLUGIN: &str = r#"
(module
  (import "extism:host/env" "alloc" (func $alloc (param i64) (result i64)))
  (import "extism:host/env" "store_u8" (func $store_u8 (param i64 i32)))
  (import "extism:host/env" "output_set" (func $output_set (param i64 i64)))
  (memory 2)
  (data (i32.const 1024) "[{\"name\":\"demo\",\"about\":\"Open a card\"}]\00")
  (data (i32.const 2048) "{\"title\":\"demo\",\"lines\":[\"hello\"]}\00")
  (func $say (param $from i32) (result i32)
    (local $out i64) (local $i i32) (local $len i32)
    (block $end
      (loop $scan
        (br_if $end (i32.eqz (i32.load8_u (i32.add (local.get $from) (local.get $i)))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $scan)))
    (local.set $len (local.get $i))
    (local.set $out (call $alloc (i64.extend_i32_u (local.get $len))))
    (local.set $i (i32.const 0))
    (block $copied
      (loop $copy
        (br_if $copied (i32.ge_u (local.get $i) (local.get $len)))
        (call $store_u8
          (i64.add (local.get $out) (i64.extend_i32_u (local.get $i)))
          (i32.load8_u (i32.add (local.get $from) (local.get $i))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $copy)))
    (call $output_set (local.get $out) (i64.extend_i32_u (local.get $len)))
    (i32.const 0))
  (func (export "shroom_commands") (result i32) (call $say (i32.const 1024)))
  (func (export "shroom_command") (result i32) (call $say (i32.const 2048)))
)
"#;

    /// Everything the app keeps is shared over the mesh: settings, keys,
    /// every session, each session's model pick, plugin wasm and images.
    #[test]
    fn app_state_extensions_and_all_sessions_follow_the_mesh() {
        let root = std::env::temp_dir().join(format!("shroom-mesh-state-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (here, there) = (root.join("here"), root.join("there"));
        std::fs::create_dir_all(&here).unwrap();
        std::fs::create_dir_all(&there).unwrap();
        let port = free_port();
        let addr: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        let mut a = Chat::open_in(here.clone());
        a.test_mesh = Some(shroom_mesh::Where::Serve(
            addr,
            here.join("mycelium").join("mesh"),
        ));
        // Two sessions exist before the mesh opens: both must be shared.
        a.dispatch(Action::Rename("first".into()));
        a.dispatch(Action::New);
        a.dispatch(Action::Rename("second".into()));
        let mut b = Chat::open_in(there.clone());
        b.test_mesh = Some(shroom_mesh::Where::Join(addr));
        a.poll();
        b.poll();
        assert!(
            settle(&mut a, &mut b, |_, b| {
                titled(b, "first").is_some() && titled(b, "second").is_some()
            }),
            "all existing sessions are shared automatically"
        );
        // A session made later is shared too.
        a.dispatch(Action::New);
        a.dispatch(Action::Rename("third".into()));
        assert!(
            settle(&mut a, &mut b, |_, b| titled(b, "third").is_some()),
            "new sessions are shared automatically"
        );

        // Settings and keys.
        a.settings.model = "mesh/model".into();
        a.settings.save(&a.app);
        let key_name = format!("SHROOM_TEST_KEY_{}", std::process::id());
        super::save_key(&a.app, &key_name, "secret").unwrap();
        assert!(
            settle(&mut a, &mut b, |_, b| {
                b.settings.model == "mesh/model"
                    && super::keys_map(&b.app).get(&key_name).map(String::as_str) == Some("secret")
            }),
            "settings and keys follow"
        );
        // SAFETY: unique test-only variable.
        unsafe { std::env::remove_var(&key_name) };

        // A session's model pick.
        let first = titled(&a, "first").unwrap();
        let first_b = titled(&b, "first").unwrap();
        a.dispatch(Action::Select(first));
        a.settings.model = "picked/model".into();
        a.remember_model();
        assert!(
            settle(&mut a, &mut b, |_, b| {
                b.store
                    .read(first_b, Slot::Model)
                    .is_some_and(|text| text.contains("picked/model"))
            }),
            "the model pick follows its session"
        );

        // Extensions (wasm in app state) load on the other device.
        let wasm = wat::parse_str(DEMO_PLUGIN).unwrap();
        a.app.set_bytes("ext/demo.wasm", &wasm);
        assert!(
            settle(&mut a, &mut b, |_, b| {
                b.ext.lock().commands().iter().any(|c| c.name == "demo")
            }),
            "the extension follows"
        );
        // Plugin state written by the other device follows too.
        let state = b"{\"count\": 2}";
        b.app
            .set("ext-state/demo", std::str::from_utf8(state).unwrap());
        assert!(
            settle(&mut a, &mut b, |_, a| {
                a.app.get("ext-state/demo").as_deref() == Some("{\"count\": 2}")
            }),
            "extension state follows"
        );

        // Images stay files under the app's images dir, not in shared state.
        let mut png = Vec::new();
        ::image::DynamicImage::ImageRgb8(::image::RgbImage::from_pixel(
            4,
            3,
            ::image::Rgb([255, 0, 0]),
        ))
        .write_to(
            &mut std::io::Cursor::new(&mut png),
            ::image::ImageFormat::Png,
        )
        .unwrap();
        a.attach_image(png.clone(), "clipboard");
        a.settle_attachments(std::time::Duration::from_secs(5));
        let file = a.attachments()[0].file.clone().expect("original saved");
        assert_eq!(std::fs::read(&file).unwrap(), png);
        assert!(
            a.app.keys_with_prefix("image/").unwrap().is_empty(),
            "images stay out of the shared app map"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_long_transcript_is_saved_in_chunks_and_reloads() {
        let (mut chat, dir) = super::motion_tests::chat_in_dir();
        let doc = chat.viewed_doc();
        let body = "❯ chunked line of a growing session\n".repeat(6000);
        assert!(body.len() > 128 * 1024);
        chat.append_to(doc, &body);
        chat.client.flush();
        let stored = chat.store.read(doc, Slot::Document).unwrap();
        assert!(
            stored.len() < 1024,
            "the document record stays small: {} bytes",
            stored.len()
        );
        assert!(!stored.contains("chunked line"), "body lives in chunks");

        let reopened = Chat::open_in(dir.clone());
        let docs = reopened.client.app().docs();
        let loaded = docs.iter().find(|d| d.id == doc).expect("document");
        assert_eq!(loaded.body, body, "the chunks rebuild the whole transcript");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn chunked_transcripts_survive_append_rename_and_reload() {
        let (mut chat, dir) = super::motion_tests::chat_in_dir();
        let doc = chat.viewed_doc();
        let first = "first line\n".repeat(12_000);
        chat.append_to(doc, &first);
        chat.client.flush();
        chat.dispatch(Action::Rename("renamed".into()));
        chat.append_to(doc, "tail\n");
        chat.client.flush();
        let reopened = Chat::open_in(dir.clone());
        let docs = reopened.client.app().docs();
        let loaded = docs.iter().find(|d| d.id == doc).expect("document");
        let mut expected = first.clone();
        expected.push_str("tail\n");
        assert_eq!(loaded.title, "renamed");
        assert_eq!(loaded.body, expected);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn temp(tag: &str) -> PathBuf {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("shroom-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// A cd in a program moves the session: its document and conversation go
    /// to that directory's project, the app follows, and it stays open.
    #[test]
    fn a_cd_moves_the_session_to_that_directories_project() {
        let (mut chat, dir) = super::motion_tests::chat_in_dir();
        let doc = chat.viewed_doc();
        chat.append_to(doc, "a line of the session\n");
        // A saved conversation next to it, as a session that ran has.
        std::fs::create_dir_all(dir.join("conversations")).unwrap();
        let saved = serde_json::to_string(&[shroom_harness::ai::Message::user("saved")]).unwrap();
        std::fs::write(dir.join("conversations").join(format!("{doc}.json")), saved).unwrap();
        let work = temp("workdir");
        std::fs::create_dir_all(&work).unwrap();
        let real = std::fs::canonicalize(&work).unwrap();
        let before = std::env::current_dir().unwrap();
        chat.apply(AgentUpdate::Cwd(real.clone()));
        let project = dir.join("projects").join(project_key(&real));
        assert_eq!(chat.project, project, "the app moved");
        assert_eq!(chat.viewed_doc(), doc, "and kept the session open");
        assert!(
            chat.store.read(doc, Slot::Document).is_some(),
            "the session is there"
        );
        let old_store = chat.local.store(&dir);
        assert!(
            old_store.read(doc, Slot::Document).is_none(),
            "and gone from the old project"
        );
        assert!(
            chat.store
                .read(doc, Slot::Log)
                .is_some_and(|log| log.contains("saved")),
            "its conversation came along as log records"
        );
        assert!(
            chat.document(doc)
                .is_some_and(|doc| doc.body.contains("a line of the session")),
            "the body came along"
        );
        let _ = std::env::set_current_dir(before);
        let _ = std::fs::remove_dir_all(&work);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Ids are per project, so the target may have the moved session's
    /// number: it takes the next one, and what the app keeps for it follows.
    #[test]
    fn a_session_moving_to_a_taken_id_takes_the_next_one() {
        let (mut chat, dir) = super::motion_tests::chat_in_dir();
        let doc = chat.viewed_doc();
        chat.append_to(doc, "mine\n");
        let work = temp("workdir-taken");
        std::fs::create_dir_all(&work).unwrap();
        let real = std::fs::canonicalize(&work).unwrap();
        let project = dir.join("projects").join(project_key(&real));
        std::fs::create_dir_all(project.join("conversations")).unwrap();
        let theirs = serde_json::json!({ "id": doc, "title": "theirs", "body": "other\n" });
        std::fs::write(project.join(format!("{doc}.json")), theirs.to_string()).unwrap();
        let before = std::env::current_dir().unwrap();
        chat.apply(AgentUpdate::Cwd(real.clone()));
        let moved = chat.viewed_doc();
        assert_ne!(moved, doc, "a free id, not theirs");
        assert_eq!(chat.renamed(doc), moved);
        assert!(
            chat.store.read(moved, Slot::Document).is_some(),
            "the moved one is there"
        );
        let kept: serde_json::Value =
            serde_json::from_str(&chat.store.read(doc, Slot::Document).unwrap()).unwrap();
        assert_eq!(
            kept["title"], "theirs",
            "the session already there is untouched"
        );
        assert!(
            chat.document(moved)
                .is_some_and(|doc| doc.body.contains("mine")),
            "the moved session is the one open"
        );
        let _ = std::env::set_current_dir(before);
        let _ = std::fs::remove_dir_all(&work);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn checkpoints_agy_and_subagents_are_isolated_per_project_even_with_matching_ids() {
        let dir = temp("project-isolation");
        std::fs::create_dir_all(&dir).unwrap();
        let proj_a = dir.join("a/repo");
        let proj_b = dir.join("b/repo");

        let chat_a = Chat::open_at(dir.clone(), proj_a.clone());
        let doc_a = chat_a.viewed_doc();
        let cp_a = chat_a.checkpoints(doc_a);
        let agy_a = chat_a.agy_home(doc_a);
        let scope_a = chat_a.agent_scope(doc_a);

        std::fs::create_dir_all(&cp_a).unwrap();
        std::fs::write(cp_a.join("marks.json"), "[]").unwrap();
        std::fs::create_dir_all(&agy_a).unwrap();
        std::fs::write(agy_a.join("shroom-lane.json"), "{}").unwrap();
        chat_a.app.set(&format!("agent/{scope_a}/a1"), "{}");
        drop(chat_a);

        let mut chat_b = Chat::open_at(dir.clone(), proj_b.clone());
        let doc_b = chat_b.viewed_doc();
        assert_eq!(doc_a, doc_b);
        let cp_b = chat_b.checkpoints(doc_b);
        let agy_b = chat_b.agy_home(doc_b);
        let scope_b = chat_b.agent_scope(doc_b);

        assert_ne!(cp_a, cp_b);
        assert_ne!(agy_a, agy_b);
        assert_ne!(scope_a, scope_b);
        std::fs::create_dir_all(&cp_b).unwrap();
        std::fs::write(cp_b.join("marks.json"), "[]").unwrap();
        std::fs::create_dir_all(&agy_b).unwrap();
        std::fs::write(agy_b.join("shroom-lane.json"), "{}").unwrap();
        chat_b.app.set(&format!("agent/{scope_b}/a1"), "{}");

        // Rekeying a moved session keeps routing its old scope, while foreign scopes are ignored.
        chat_b.scope_docs.insert(scope_a.clone(), doc_b);
        chat_b.rekey(doc_b, 99);
        assert_eq!(chat_b.resolve_scope(&scope_a), Some(99));
        assert_eq!(chat_b.resolve_scope("other-project#1"), None);
        drop(chat_b);

        let mut chat_a = Chat::open_at(dir.clone(), proj_a);
        chat_a.delete_session(doc_a);
        assert!(!cp_a.exists(), "deleted session checkpoints are removed");
        assert!(!agy_a.exists(), "deleted session agy home is removed");
        assert!(
            chat_a
                .app
                .keys_with_prefix(&format!("agent/{scope_a}/"))
                .unwrap()
                .is_empty(),
            "deleted session subagents are removed"
        );
        assert!(cp_b.exists(), "other project checkpoints stay intact");
        assert!(agy_b.exists(), "other project agy home stays intact");
        assert!(
            chat_a.app.get(&format!("agent/{scope_b}/a1")).is_some(),
            "other project subagents stay intact"
        );

        let _ = std::fs::remove_dir_all(dir);
    }
}
