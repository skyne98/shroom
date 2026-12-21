//! The background half: a thread with a runtime that owns the mesh client,
//! folds each session's streams, and talks to the app in the app's own terms
//! — its transcript text, its records. Every message across that seam is a
//! *snapshot* (the whole text, the whole log), so applying one twice is
//! harmless and no op can echo back as a change.
//!
//! What goes on the wire stays minimal: the driver diffs a snapshot against
//! what the stream already holds and appends the new part — or, when the new
//! snapshot does not extend the old (a rewind, a compaction), one entry that
//! says what replaced it.
//!
//! Nothing is published before the stream has been replayed: a device that
//! opens a session last must not write its empty view over everyone's.

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::Sender;

use shroom_backend::transcript::{self, Record};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

use crate::{Announce, AppStore, Merge, Mesh, SESSIONS_MAP, SessionMeta, TurnCommand};

/// One change to a session's rendered transcript.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum View {
    /// The whole transcript, replacing what a reader has.
    Set { text: String },
    /// Text appended at the end.
    Append { text: String },
    /// Cut back to this many bytes (a rewind).
    Cut { len: usize },
    /// A startup snapshot: fills an empty transcript or extends a prefix,
    /// and is ignored when the stream has already moved on, so two apps
    /// opening together cannot append the same text twice or roll it back.
    Seed { text: String },
}

impl View {
    fn apply(&self, text: &mut String) {
        match self {
            View::Set { text: next } => *text = next.clone(),
            View::Append { text: more } => text.push_str(more),
            View::Cut { len } => {
                if *len < text.len() && text.is_char_boundary(*len) {
                    text.truncate(*len);
                }
            }
            View::Seed { text: next } => {
                if text.is_empty() && !next.is_empty() {
                    *text = next.clone();
                } else if next.len() > text.len() && next.starts_with(text.as_str()) {
                    text.push_str(&next[text.len()..]);
                }
            }
        }
    }
}

/// Where an app's mesh is.
#[derive(Clone, Debug)]
pub enum Where {
    /// A node of this app's own at this address, its log kept in this
    /// directory. Keep the process alive and it serves the others.
    Serve(std::net::SocketAddr, std::path::PathBuf),
    /// The node another app serves.
    Join(std::net::SocketAddr),
    /// Join any of `peers` using a shared cluster secret (for example
    /// derived from `mycelium::tailnet_secret`). Retries until reachable.
    JoinSecret {
        peers: Vec<mycelium::Peer>,
        secret: String,
    },
    /// Zero configuration: discover this machine on Tailscale, join an
    /// existing Shroom node on the tailnet, or serve one here. The log lives
    /// in this directory.
    Tailnet(std::path::PathBuf),
}

enum At {
    Ready(Mesh),
    Serve(std::net::SocketAddr, std::path::PathBuf),
    Join(std::net::SocketAddr),
    JoinSecret(Vec<mycelium::Peer>, String),
    Tailnet(std::path::PathBuf),
}

/// What the app tells the mesh.
pub enum Ask {
    /// This session is shared: list it for other devices, and follow it.
    Share {
        key: String,
        title: String,
        project: String,
    },
    /// Update this session's real-time metadata in `shroom.sessions`.
    Meta { key: String, meta: SessionMeta },
    /// Subscribe on-demand to one session's transcript, log, live, and cmd streams.
    Watch(String),
    /// Unsubscribe from one session's streams (on-demand mode).
    Unwatch(String),
    /// The session's transcript now reads exactly this.
    Body { key: String, text: String },
    /// A startup snapshot of the transcript: only fills an empty stream.
    SeedBody { key: String, text: String },
    /// The conversation the model sees is exactly these records.
    Log { key: String, records: Vec<Record> },
    /// A startup snapshot of the conversation: only fills an empty stream.
    SeedLog { key: String, records: Vec<Record> },
    /// What this app's run in a session is doing right now, as the same
    /// serialized live rows the answering app draws. Empty clears it.
    Live { key: String, text: String },
    /// Publish this app-state key's latest local envelope to the mesh.
    PublishState { key: String },
    /// Ask the session's owning device to run a prompt on this session.
    Prompt {
        key: String,
        id: String,
        text: String,
        model: Option<String>,
        effort: Option<String>,
    },
    /// Ask the session's owning device to abort its running turn.
    Abort { key: String },
}

/// What the mesh tells the app.
#[derive(Clone, Debug)]
pub enum Heard {
    /// A session this device does not have yet.
    Session {
        key: String,
        title: String,
        project: String,
    },
    /// Real-time metadata update for a session from `shroom.sessions`.
    Meta { key: String, meta: SessionMeta },
    /// The transcript, as every device has it.
    Body { key: String, text: String },
    /// The conversation, as every device has it.
    Log { key: String, records: Vec<Record> },
    /// Another app's run in this session, as it last streamed it. Empty
    /// means that run ended (or stopped answering).
    Live { key: String, text: String },
    /// App-wide state (settings, extensions, images, keys) changed.
    State { key: String, value: Option<String> },
    /// Another device asked the session's owner to run a prompt.
    Prompt {
        key: String,
        id: String,
        text: String,
        model: Option<String>,
        effort: Option<String>,
    },
    /// Another device asked the session's owner to abort its running turn.
    Abort { key: String },
    /// Mesh link connectivity changed.
    Status {
        connected: bool,
        detail: Option<String>,
    },
}

/// Send-only half of a [`Link`]: cloneable and lock-free, so publishers never
/// contend with a thread blocking on the [`Heard`] receiver.
#[derive(Clone)]
pub struct LinkSender {
    ask: UnboundedSender<Ask>,
}

impl LinkSender {
    pub fn share(&self, key: &str, title: &str, project: &str) {
        let _ = self.ask.send(Ask::Share {
            key: key.into(),
            title: title.into(),
            project: project.into(),
        });
    }

    pub fn meta(&self, key: &str, meta: SessionMeta) {
        let _ = self.ask.send(Ask::Meta {
            key: key.into(),
            meta,
        });
    }

    pub fn watch_session(&self, key: &str) {
        let _ = self.ask.send(Ask::Watch(key.into()));
    }

    pub fn unwatch_session(&self, key: &str) {
        let _ = self.ask.send(Ask::Unwatch(key.into()));
    }

    pub fn body(&self, key: &str, text: &str) {
        let _ = self.ask.send(Ask::Body {
            key: key.into(),
            text: text.into(),
        });
    }

    pub fn seed_body(&self, key: &str, text: &str) {
        let _ = self.ask.send(Ask::SeedBody {
            key: key.into(),
            text: text.into(),
        });
    }

    pub fn publish_state(&self, key: &str) {
        let _ = self.ask.send(Ask::PublishState { key: key.into() });
    }

    pub fn log(&self, key: &str, records: &[Record]) {
        let _ = self.ask.send(Ask::Log {
            key: key.into(),
            records: records.to_vec(),
        });
    }

    pub fn seed_log(&self, key: &str, records: &[Record]) {
        let _ = self.ask.send(Ask::SeedLog {
            key: key.into(),
            records: records.to_vec(),
        });
    }

    pub fn live(&self, key: &str, text: &str) {
        let _ = self.ask.send(Ask::Live {
            key: key.into(),
            text: text.into(),
        });
    }

    pub fn prompt(
        &self,
        key: &str,
        id: &str,
        text: &str,
        model: Option<String>,
        effort: Option<String>,
    ) {
        let _ = self.ask.send(Ask::Prompt {
            key: key.into(),
            id: id.into(),
            text: text.into(),
            model,
            effort,
        });
    }

    pub fn abort(&self, key: &str) {
        let _ = self.ask.send(Ask::Abort { key: key.into() });
    }
}

/// The app's end of the mesh: publishing is a send, and `poll` collects what
/// arrived without ever waiting on the network.
pub struct Link {
    ask: UnboundedSender<Ask>,
    heard: std::sync::mpsc::Receiver<Heard>,
}

fn into_at(at: Where) -> At {
    match at {
        Where::Serve(addr, dir) => At::Serve(addr, dir),
        Where::Join(addr) => At::Join(addr),
        Where::JoinSecret { peers, secret } => At::JoinSecret(peers, secret),
        Where::Tailnet(dir) => At::Tailnet(dir),
    }
}

struct LinkMem {
    on_demand: bool,
    follow_keys: HashSet<String>,
    shares: HashMap<String, (String, String)>,
    metas: HashMap<String, SessionMeta>,
}

impl Link {
    /// Sync in the background, following the keys this device shares.
    pub fn start(mesh: Mesh, keys: Vec<String>) -> Link {
        Link::spawn(At::Ready(mesh), keys, None, false)
    }

    /// Sync sessions and the app's shared key/value state.
    pub fn start_shared(mesh: Mesh, keys: Vec<String>, app: AppStore) -> Link {
        Link::spawn(At::Ready(mesh), keys, Some(app), false)
    }

    /// Sync in the background from a mesh of this app's own, or from another
    /// app's. Never blocks: the node, or the connection, is made on the sync
    /// thread, and what is published before it is up waits in the channel.
    pub fn open(at: Where, keys: Vec<String>) -> Link {
        Link::spawn(into_at(at), keys, None, false)
    }

    /// Open a mesh and replicate the app's shared key/value state as well as
    /// session streams.
    pub fn open_shared(at: Where, keys: Vec<String>, app: AppStore) -> Link {
        Link::spawn(into_at(at), keys, Some(app), false)
    }

    /// Open a mesh in lazy, on-demand mode (for mobile/remote viewers like
    /// Vibro): syncs only real-time session metadata (`shroom.sessions`) and
    /// light model/settings state on connect, and follows `view`/`log`/`live`
    /// streams only for sessions explicitly requested via `watch_session`.
    pub fn open_on_demand(at: Where, app: AppStore) -> Link {
        Link::spawn(into_at(at), Vec::new(), Some(app), true)
    }

    fn spawn(at: At, keys: Vec<String>, app: Option<AppStore>, on_demand: bool) -> Link {
        let (ask, mut asking) = tokio::sync::mpsc::unbounded_channel();
        let (telling, heard) = std::sync::mpsc::channel();
        // This app instance on the live channels; another window of this app
        // has its own, so it hears this one and this one ignores itself.
        let origin = crate::random_hex();
        std::thread::Builder::new()
            .name("shroom-mesh".into())
            .spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                runtime.block_on(async move {
                    let mut mem = LinkMem {
                        on_demand,
                        follow_keys: keys.into_iter().collect(),
                        shares: HashMap::new(),
                        metas: HashMap::new(),
                    };
                    let mut ready = match &at {
                        At::Ready(mesh) => Some(mesh.clone()),
                        _ => None,
                    };
                    loop {
                        if asking.is_closed() {
                            break;
                        }
                        let mut node = None;
                        let mut platform = None;
                        let (mesh, reconnectable) = match &at {
                            At::Ready(_) => match ready.take() {
                                Some(m) => (m, false),
                                None => break,
                            },
                            At::Serve(addr, dir) => match Mesh::serve(*addr, dir).await {
                                Ok((running, mesh)) => {
                                    node = Some(running);
                                    (mesh, false)
                                }
                                Err(_) => match reach(*addr).await {
                                    Some(mesh) => (mesh, true),
                                    None => break,
                                },
                            },
                            At::Join(addr) => match reach(*addr).await {
                                Some(mesh) => (mesh, true),
                                None => {
                                    let _ = telling.send(Heard::Status {
                                        connected: false,
                                        detail: Some(format!("could not reach {addr}")),
                                    });
                                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                                    continue;
                                }
                            },
                            At::JoinSecret(peers, secret) => {
                                match reach_secret(peers.clone(), secret.clone(), &asking, &telling)
                                    .await
                                {
                                    Some(mesh) => (mesh, true),
                                    None => break,
                                }
                            }
                            At::Tailnet(dir) => {
                                let opened = tailnet_app(dir.clone(), &asking, &telling).await;
                                let Some(opened) = opened else { break };
                                let mesh = Mesh::at(opened.mycelium().clone());
                                platform = Some(opened);
                                (mesh, true)
                            }
                        };
                        let reconnect = sync(
                            mesh,
                            app.clone(),
                            &mut asking,
                            &telling,
                            &origin,
                            &mut mem,
                            reconnectable,
                        )
                        .await;
                        drop(platform);
                        drop(node);
                        if !reconnect || asking.is_closed() {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    }
                });
            })
            .ok();
        Link { ask, heard }
    }

    pub fn share(&self, key: &str, title: &str, project: &str) {
        let _ = self.ask.send(Ask::Share {
            key: key.into(),
            title: title.into(),
            project: project.into(),
        });
    }

    pub fn meta(&self, key: &str, meta: SessionMeta) {
        let _ = self.ask.send(Ask::Meta {
            key: key.into(),
            meta,
        });
    }

    pub fn watch_session(&self, key: &str) {
        let _ = self.ask.send(Ask::Watch(key.into()));
    }

    pub fn unwatch_session(&self, key: &str) {
        let _ = self.ask.send(Ask::Unwatch(key.into()));
    }

    pub fn body(&self, key: &str, text: &str) {
        let _ = self.ask.send(Ask::Body {
            key: key.into(),
            text: text.into(),
        });
    }

    /// Publish a session's startup transcript without rolling back a stream
    /// another app has already moved on.
    pub fn seed_body(&self, key: &str, text: &str) {
        let _ = self.ask.send(Ask::SeedBody {
            key: key.into(),
            text: text.into(),
        });
    }

    /// Push the local state envelope for `key` to the mesh.
    pub fn publish_state(&self, key: &str) {
        let _ = self.ask.send(Ask::PublishState { key: key.into() });
    }

    pub fn log(&self, key: &str, records: &[Record]) {
        let _ = self.ask.send(Ask::Log {
            key: key.into(),
            records: records.to_vec(),
        });
    }

    /// Publish a session's startup conversation without rolling back a log
    /// another app has already moved on.
    pub fn seed_log(&self, key: &str, records: &[Record]) {
        let _ = self.ask.send(Ask::SeedLog {
            key: key.into(),
            records: records.to_vec(),
        });
    }

    /// Stream what this app's run in `key` is doing now. Ephemeral: it lives
    /// only on the mesh channel while the run does, and an empty text clears
    /// the other apps' copy.
    pub fn live(&self, key: &str, text: &str) {
        let _ = self.ask.send(Ask::Live {
            key: key.into(),
            text: text.into(),
        });
    }

    /// Ask the owning device of `key` to run a prompt on this session.
    pub fn prompt(
        &self,
        key: &str,
        id: &str,
        text: &str,
        model: Option<String>,
        effort: Option<String>,
    ) {
        let _ = self.ask.send(Ask::Prompt {
            key: key.into(),
            id: id.into(),
            text: text.into(),
            model,
            effort,
        });
    }

    /// Ask the owning device of `key` to cancel its currently running turn.
    pub fn abort(&self, key: &str) {
        let _ = self.ask.send(Ask::Abort { key: key.into() });
    }

    /// What arrived since the last call. Never blocks.
    pub fn poll(&self) -> Option<Heard> {
        self.heard.try_recv().ok()
    }

    /// Wait up to `timeout` for the next event without busy-polling.
    pub fn recv_timeout(&self, timeout: std::time::Duration) -> Option<Heard> {
        self.heard.recv_timeout(timeout).ok()
    }

    /// Split into a lock-free [`LinkSender`] and the blocking [`Heard`] receiver.
    pub fn split(self) -> (LinkSender, std::sync::mpsc::Receiver<Heard>) {
        (LinkSender { ask: self.ask }, self.heard)
    }
}

enum Update {
    Session(Announce),
    Meta(SessionMeta),
    /// The whole text, whether the replay that produced it is done, and the
    /// entry it came from: `None` is a stream that had none yet, which is
    /// nothing to tell an app (its own text is the truth until it publishes).
    Text(String, bool, Option<u64>),
    /// The whole log, whether the replay that produced it is done, and the
    /// entry it came from: `None` is an empty stream.
    Records(Vec<Record>, bool, Option<u64>),
    /// One app's latest live tail for this session.
    Live(String),
    /// A remote turn command (prompt or abort) for this session.
    Command(TurnCommand),
}

/// One app's in-flight rows on a session's ephemeral live channel.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
struct LiveFrame {
    /// Which app/process published it: never apply our own heartbeat back.
    origin: String,
    text: String,
}

fn live_name(key: &str) -> String {
    format!("session/{key}/live")
}

const LIVE_TAG: &str = "shroom.live";

#[derive(Default)]
struct Synced {
    text: Option<String>,
    text_done: bool,
    /// The entries this device appended: they are already its own text, and
    /// applying them back would undo what it wrote since.
    own: HashSet<u64>,
    /// A remote entry arrived since this device last told the app. Kept per
    /// entry, not just the last one: a replay can end on this device's own
    /// entry after an earlier remote one, and that remote change still has
    /// to reach the app.
    text_remote: bool,
    /// The last body this app itself put in, until the stream reaches it.
    local_text: Option<String>,
    /// The highest stream entry this device appended.
    last_own: Option<u64>,
    /// A body published before the replay: held, then diffed against it,
    /// and whether it was just the app's startup snapshot.
    pending_text: Option<(String, bool)>,
    /// The folded conversation (a rewrite replaces what came before it).
    records: Vec<Record>,
    records_done: bool,
    own_records: HashSet<u64>,
    records_remote: bool,
    pending_records: Option<(Vec<Record>, bool)>,
}

const STATE_MAP: &str = "shroom.shared.state";

fn is_shared_state_key(key: &str, light_only: bool) -> bool {
    if matches!(key, "models" | "models_at" | "timing") || key.starts_with("agent/") {
        return false;
    }
    if light_only {
        return matches!(key, "settings" | "available_models" | "providers")
            || key.starts_with("model:");
    }
    true
}

async fn sync_state(mesh: Mesh, app: AppStore, heard: Sender<Heard>, light_only: bool) {
    let shared = mesh.db().map::<String, String>(STATE_MAP);
    let Ok(mut watch) = shared.watch().await else {
        return;
    };
    let mut shared_keys = HashSet::new();
    if light_only {
        // Fetch only the few small keys remote UIs need, never the full map.
        for key in shared.keys().await.unwrap_or_default() {
            if !is_shared_state_key(&key, true) {
                continue;
            }
            shared_keys.insert(key.clone());
            if let Ok(Some(raw)) = shared.get(&key).await
                && let Merge::Applied(value) = app.merge_remote(&key, &raw)
            {
                let _ = heard.send(Heard::State { key, value });
            }
        }
    } else {
        let entries = shared.entries().await.unwrap_or_default();
        for (key, raw) in entries {
            if !is_shared_state_key(&key, false) {
                continue;
            }
            shared_keys.insert(key.clone());
            match app.merge_remote(&key, &raw) {
                Merge::Applied(value) => {
                    let _ = heard.send(Heard::State { key, value });
                }
                Merge::LocalNewer => {
                    if let Ok(Some(local)) = app.raw(&key) {
                        let _ = shared.set(&key, &local).await;
                    }
                }
                Merge::Equal => {}
            }
        }
        for (key, raw) in app.all_raw().unwrap_or_default() {
            if is_shared_state_key(&key, false) && !shared_keys.contains(&key) {
                let _ = shared.set(&key, &raw).await;
            }
        }
    }
    while let Some((key, value)) = watch.recv().await {
        if !is_shared_state_key(&key, light_only) {
            continue;
        }
        match value {
            Some(raw) => match app.merge_remote(&key, &raw) {
                Merge::Applied(value) => {
                    let _ = heard.send(Heard::State { key, value });
                }
                Merge::LocalNewer => {
                    if !light_only && let Ok(Some(local)) = app.raw(&key) {
                        let _ = shared.set(&key, &local).await;
                    }
                }
                Merge::Equal => {}
            },
            None => {
                if let Some(old) = app.remote_remove(&key)
                    && old.is_some()
                {
                    let _ = heard.send(Heard::State { key, value: None });
                }
            }
        }
    }
}

async fn sync_sessions_map(
    mesh: Mesh,
    updates: UnboundedSender<(String, Update)>,
    initial_metas: HashMap<String, SessionMeta>,
) {
    let map = mesh.db().map::<String, String>(SESSIONS_MAP);
    let Ok(mut watch) = map.watch().await else {
        return;
    };
    let mut existing = HashSet::new();
    for (key, raw) in map.entries().await.unwrap_or_default() {
        existing.insert(key.clone());
        if let Ok(meta) = serde_json::from_str::<SessionMeta>(&raw) {
            let _ = updates.send((key, Update::Meta(meta)));
        }
    }
    for (key, meta) in initial_metas {
        if !existing.contains(&key)
            && let Ok(raw) = serde_json::to_string(&meta)
        {
            let _ = map.set(&key, &raw).await;
        }
    }
    while let Some((key, value)) = watch.recv().await {
        if let Some(raw) = value
            && let Ok(meta) = serde_json::from_str::<SessionMeta>(&raw)
        {
            let _ = updates.send((key, Update::Meta(meta)));
        }
    }
}

async fn sync(
    mesh: Mesh,
    app: Option<AppStore>,
    ask: &mut UnboundedReceiver<Ask>,
    heard: &Sender<Heard>,
    origin: &str,
    mem: &mut LinkMem,
    reconnectable: bool,
) -> bool {
    let own_prefix = app.as_ref().map(|app| format!("{}.", app.device()));
    let mut bg_tasks: Vec<tokio::task::AbortHandle> = Vec::new();
    if let Some(app) = app.clone() {
        let mesh = mesh.clone();
        let heard = heard.clone();
        let light = mem.on_demand;
        bg_tasks.push(
            tokio::spawn(async move { sync_state(mesh, app, heard, light).await }).abort_handle(),
        );
    }
    let (updates, mut update) = tokio::sync::mpsc::unbounded_channel::<(String, Update)>();
    let mut watched: HashSet<String> = HashSet::new();
    let mut watched_tasks: HashMap<String, Vec<tokio::task::AbortHandle>> = HashMap::new();
    let mut synced: HashMap<String, Synced> = HashMap::new();
    let mut known_announces: HashMap<String, (String, String)> = HashMap::new();
    let mut known_metas: HashMap<String, SessionMeta> = HashMap::new();

    bg_tasks.push(
        tokio::spawn(sync_sessions_map(
            mesh.clone(),
            updates.clone(),
            mem.metas.clone(),
        ))
        .abort_handle(),
    );

    // Sessions announced on the legacy stream by any device (kept for backwards
    // compatibility and tests).
    {
        let mesh = mesh.clone();
        let updates = updates.clone();
        bg_tasks.push(
            tokio::spawn(async move {
                let Ok(mut lines) = mesh.sessions().watch(0).await else {
                    return;
                };
                while let Some((_, line)) = lines.recv().await {
                    if let Ok(announce) = serde_json::from_str::<Announce>(&line) {
                        let _ = updates.send((announce.key.clone(), Update::Session(announce)));
                    }
                }
            })
            .abort_handle(),
        );
    }

    let with_view = !mem.on_demand;
    for key in mem.follow_keys.iter().cloned().collect::<Vec<_>>() {
        let cmd_seen =
            tokio::time::timeout(std::time::Duration::from_secs(1), mesh.cmd(&key).len())
                .await
                .ok()
                .and_then(Result::ok);
        follow(
            &mesh,
            &updates,
            &mut watched,
            &mut watched_tasks,
            &key,
            origin,
            cmd_seen,
            with_view,
        );
    }
    for (key, (title, project)) in &mem.shares {
        if !mem.on_demand || mem.follow_keys.contains(key) {
            follow(
                &mesh,
                &updates,
                &mut watched,
                &mut watched_tasks,
                key,
                origin,
                None,
                with_view,
            );
        }
        let _ = mesh
            .announce(&Announce {
                key: key.clone(),
                title: title.clone(),
                project: project.clone(),
            })
            .await;
    }

    let _ = heard.send(Heard::Status {
        connected: true,
        detail: None,
    });

    let mut retry = tokio::time::interval(tokio::time::Duration::from_millis(250));
    retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut idle_ticks = 0u32;
    let mut failed_probes = 0u8;
    let mut should_reconnect = false;
    while let Some(next) = next(ask, &mut update, &mut retry).await {
        match next {
            Next::Update(key, Update::Meta(meta)) => {
                idle_ticks = 0;
                failed_probes = 0;
                known_metas.insert(key.clone(), meta.clone());
                if !mem.on_demand {
                    let own_other_project = own_prefix
                        .as_deref()
                        .is_some_and(|prefix| key.starts_with(prefix))
                        && !watched.contains(&key);
                    if !own_other_project {
                        follow(
                            &mesh,
                            &updates,
                            &mut watched,
                            &mut watched_tasks,
                            &key,
                            origin,
                            None,
                            with_view,
                        );
                    }
                }
                let _ = heard.send(Heard::Meta { key, meta });
            }
            Next::Update(_, Update::Session(announce)) => {
                idle_ticks = 0;
                failed_probes = 0;
                known_announces.insert(
                    announce.key.clone(),
                    (announce.title.clone(), announce.project.clone()),
                );
                if !mem.on_demand {
                    // Sessions belonging to this device that were not passed in
                    // `keys` (or shared) live in other projects on this machine
                    // and are ignored by the UI; do not replay their streams or
                    // subscribe to their live channels.
                    let own_other_project = own_prefix
                        .as_deref()
                        .is_some_and(|prefix| announce.key.starts_with(prefix))
                        && !watched.contains(&announce.key);
                    if !own_other_project {
                        follow(
                            &mesh,
                            &updates,
                            &mut watched,
                            &mut watched_tasks,
                            &announce.key,
                            origin,
                            None,
                            with_view,
                        );
                    }
                }
                let _ = heard.send(Heard::Session {
                    key: announce.key,
                    title: announce.title,
                    project: announce.project,
                });
            }
            Next::Update(key, Update::Text(text, done, at)) => {
                let state = synced.entry(key.clone()).or_default();
                state.text = Some(text);
                state.text_done = done;
                if let Some(at) = at
                    && !state.own.contains(&at)
                {
                    state.text_remote = true;
                }
                if !done {
                    continue;
                }
                // A body published before the replay: now it can be diffed
                // against what the stream holds, and it is already on the
                // app's screen — nothing to tell it back.
                if let Some((pending, seed)) = state.pending_text.clone() {
                    let settled = settle_body(&mesh, &key, state, heard, pending, seed).await;
                    if settled {
                        state.pending_text = None;
                    }
                    // Kept for the retry tick; the diff must not be lost
                    // just because the node blinked.
                    continue;
                }
                // While our own entries are still ahead in the stream, a
                // remote entry behind them is only an intermediate state:
                // applying it now would undo what the app already wrote.
                if state.local_text.is_some()
                    && let (Some(at), Some(last)) = (at, state.last_own)
                    && at < last
                {
                    continue;
                }
                // A local body is already on the app's screen. Only tell
                // the app when the stream moved past it, never back to it.
                if let Some(local) = state.local_text.take() {
                    let text = state.text.clone().unwrap_or_default();
                    if text != local {
                        let _ = heard.send(Heard::Body { key, text });
                    }
                    state.text_remote = false;
                    continue;
                }
                // A stream with nothing in it yet says nothing about the
                // app's own text, and what this device wrote is already on
                // its screen.
                if state.text_remote {
                    let text = state.text.clone().unwrap_or_default();
                    let _ = heard.send(Heard::Body { key, text });
                    state.text_remote = false;
                }
            }
            Next::Update(key, Update::Records(records, done, at)) => {
                let state = synced.entry(key.clone()).or_default();
                state.records = records;
                state.records_done = done;
                if let Some(at) = at
                    && !state.own_records.contains(&at)
                {
                    state.records_remote = true;
                }
                if !done {
                    continue;
                }
                if let Some((pending, seed)) = state.pending_records.clone() {
                    let settled = settle_records(&mesh, &key, state, heard, pending, seed).await;
                    if settled {
                        state.pending_records = None;
                    }
                    continue;
                }
                if state.records_remote {
                    let records = state.records.clone();
                    let _ = heard.send(Heard::Log { key, records });
                    state.records_remote = false;
                }
            }
            Next::Ask(Ask::Share {
                key,
                title,
                project,
            }) => {
                mem.shares
                    .insert(key.clone(), (title.clone(), project.clone()));
                if !mem.on_demand || mem.follow_keys.contains(&key) {
                    let cmd_seen = if watched.contains(&key) {
                        None
                    } else {
                        tokio::time::timeout(
                            std::time::Duration::from_secs(1),
                            mesh.cmd(&key).len(),
                        )
                        .await
                        .ok()
                        .and_then(Result::ok)
                    };
                    follow(
                        &mesh,
                        &updates,
                        &mut watched,
                        &mut watched_tasks,
                        &key,
                        origin,
                        cmd_seen,
                        with_view,
                    );
                }
                if known_announces.get(&key) != Some(&(title.clone(), project.clone())) {
                    known_announces.insert(key.clone(), (title.clone(), project.clone()));
                    let announce = Announce {
                        key,
                        title,
                        project,
                    };
                    let _ = mesh.announce(&announce).await;
                }
            }
            Next::Ask(Ask::Meta { key, meta }) => {
                mem.metas.insert(key.clone(), meta.clone());
                if known_metas.get(&key) != Some(&meta)
                    && let Ok(raw) = serde_json::to_string(&meta)
                {
                    known_metas.insert(key.clone(), meta);
                    let map = mesh.db().map::<String, String>(SESSIONS_MAP);
                    let _ = map.set(&key, &raw).await;
                }
            }
            Next::Ask(Ask::Watch(key)) => {
                mem.follow_keys.insert(key.clone());
                let cmd_seen = if watched.contains(&key) {
                    None
                } else {
                    tokio::time::timeout(std::time::Duration::from_secs(1), mesh.cmd(&key).len())
                        .await
                        .ok()
                        .and_then(Result::ok)
                };
                follow(
                    &mesh,
                    &updates,
                    &mut watched,
                    &mut watched_tasks,
                    &key,
                    origin,
                    cmd_seen,
                    with_view,
                );
            }
            Next::Ask(Ask::Unwatch(key)) => {
                mem.follow_keys.remove(&key);
                unfollow(&key, &mut watched, &mut watched_tasks, &mut synced);
            }
            Next::Update(key, Update::Live(text)) => {
                idle_ticks = 0;
                failed_probes = 0;
                let _ = heard.send(Heard::Live { key, text });
            }
            Next::Update(key, Update::Command(cmd)) => {
                idle_ticks = 0;
                failed_probes = 0;
                match cmd {
                    TurnCommand::Prompt {
                        id,
                        text,
                        model,
                        effort,
                        ..
                    } => {
                        let _ = heard.send(Heard::Prompt {
                            key,
                            id,
                            text,
                            model,
                            effort,
                        });
                    }
                    TurnCommand::Abort { .. } => {
                        let _ = heard.send(Heard::Abort { key });
                    }
                }
            }
            Next::Ask(Ask::Live { key, text }) => {
                let stream = mesh
                    .db()
                    .stream::<LiveFrame>(&live_name(&key))
                    .type_tag(LIVE_TAG)
                    .ephemeral();
                let _ = stream
                    .append(&LiveFrame {
                        origin: origin.to_string(),
                        text,
                    })
                    .await;
            }
            Next::Ask(Ask::Prompt {
                key,
                id,
                text,
                model,
                effort,
            }) => {
                let cmd = TurnCommand::Prompt {
                    id,
                    text,
                    model,
                    effort,
                    from: origin.to_string(),
                };
                for _ in 0..5 {
                    if mesh.append_cmd(&key, &cmd).await.is_ok() {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
            }
            Next::Ask(Ask::Abort { key }) => {
                let cmd = TurnCommand::Abort {
                    from: origin.to_string(),
                };
                let _ = mesh.append_cmd(&key, &cmd).await;
            }
            Next::Ask(Ask::Body { key, text }) => {
                take_body(&mesh, &key, &mut synced, heard, text, false).await;
            }
            Next::Ask(Ask::SeedBody { key, text }) => {
                take_body(&mesh, &key, &mut synced, heard, text, true).await;
            }
            Next::Ask(Ask::Log { key, records }) => {
                take_records(&mesh, &key, &mut synced, heard, records, false).await;
            }
            Next::Ask(Ask::SeedLog { key, records }) => {
                take_records(&mesh, &key, &mut synced, heard, records, true).await;
            }
            Next::Ask(Ask::PublishState { key }) => {
                if is_shared_state_key(&key, false)
                    && let Some(app) = app.as_ref()
                    && let Ok(Some(raw)) = app.raw(&key)
                {
                    let shared = mesh.db().map::<String, String>(STATE_MAP);
                    let _ = shared.set(&key, &raw).await;
                }
            }
            Next::Retry => {
                flush_pending(&mesh, &mut synced, heard).await;
                if reconnectable {
                    idle_ticks += 1;
                    if idle_ticks >= 24 {
                        idle_ticks = 0;
                        let ok = tokio::time::timeout(
                            std::time::Duration::from_secs(3),
                            mesh.db().members(),
                        )
                        .await
                        .is_ok_and(|res| res.is_ok());
                        if ok {
                            failed_probes = 0;
                        } else {
                            failed_probes += 1;
                            if failed_probes >= 2 {
                                let _ = heard.send(Heard::Status {
                                    connected: false,
                                    detail: Some("reconnecting…".into()),
                                });
                                should_reconnect = true;
                                break;
                            }
                        }
                    }
                }
            }
        }
    }
    for handle in bg_tasks {
        handle.abort();
    }
    for handles in watched_tasks.into_values() {
        for handle in handles {
            handle.abort();
        }
    }
    should_reconnect
}

enum Next {
    Update(String, Update),
    Ask(Ask),
    Retry,
}

/// Retry snapshots whose publish failed: nothing is advanced locally until
/// the stream accepted it, so the next diff still sees what is missing.
async fn flush_pending(mesh: &Mesh, synced: &mut HashMap<String, Synced>, heard: &Sender<Heard>) {
    for (key, state) in synced.iter_mut() {
        if state.text_done
            && let Some((pending, seed)) = state.pending_text.clone()
        {
            let settled = settle_body(mesh, key, state, heard, pending, seed).await;
            if settled {
                state.pending_text = None;
            }
        }
        if state.records_done
            && let Some((pending, seed)) = state.pending_records.clone()
        {
            let settled = settle_records(mesh, key, state, heard, pending, seed).await;
            if settled {
                state.pending_records = None;
            }
        }
    }
}

/// Whichever comes first: a change from a stream, or a message from the app.
async fn next(
    ask: &mut UnboundedReceiver<Ask>,
    update: &mut UnboundedReceiver<(String, Update)>,
    retry: &mut tokio::time::Interval,
) -> Option<Next> {
    tokio::select! {
        biased;
        // What this app just did goes first: a waiting remote entry must
        // not be applied on top of a local change before it is published.
        asked = ask.recv() => asked.map(Next::Ask),
        announced = update.recv() => announced.map(|(key, update)| Next::Update(key, update)),
        _ = retry.tick() => Some(Next::Retry),
    }
}

/// Zero-configuration tailnet sync: Shroom opens itself as a Mycelium app.
/// Mycelium discovers this machine on Tailscale, joins an existing Shroom
/// node, or serves one. Wait for Tailscale to be logged in; until then Shroom
/// stays local and retries.
async fn tailnet_app(
    dir: std::path::PathBuf,
    ask: &UnboundedReceiver<Ask>,
    heard: &Sender<Heard>,
) -> Option<mycelium::App> {
    loop {
        if ask.is_closed() {
            return None;
        }
        match mycelium::App::open_in("shroom", &dir).await {
            Ok(app) => return Some(app),
            Err(err) => {
                let _ = heard.send(Heard::Status {
                    connected: false,
                    detail: Some(err.to_string()),
                });
                tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;
            }
        }
    }
}

/// Join any of `peers` using a shared cluster secret, racing all candidate
/// peers in parallel each round and retrying until one answers or the link is
/// dropped.
async fn reach_secret(
    peers: Vec<mycelium::Peer>,
    secret: String,
    ask: &UnboundedReceiver<Ask>,
    heard: &Sender<Heard>,
) -> Option<Mesh> {
    if peers.is_empty() {
        let _ = heard.send(Heard::Status {
            connected: false,
            detail: Some("no tailnet peers online".into()),
        });
        return None;
    }
    loop {
        if ask.is_closed() {
            return None;
        }
        let mut set = tokio::task::JoinSet::new();
        for peer in peers.clone() {
            let secret = secret.clone();
            set.spawn(async move { Mesh::connect_secret(vec![peer], secret).await });
        }
        let mut last_err: Option<String> = None;
        let round = tokio::time::timeout(std::time::Duration::from_secs(8), async {
            while let Some(joined) = set.join_next().await {
                match joined {
                    Ok(Ok(mesh)) => return Some(mesh),
                    Ok(Err(err)) => last_err = Some(err),
                    Err(_) => {}
                }
            }
            None
        })
        .await;
        set.abort_all();
        match round {
            Ok(Some(mesh)) => return Some(mesh),
            Ok(None) => {
                let _ = heard.send(Heard::Status {
                    connected: false,
                    detail: Some(
                        last_err.unwrap_or_else(|| "waiting for PC shroom node on tailnet".into()),
                    ),
                });
            }
            Err(_) => {
                let _ = heard.send(Heard::Status {
                    connected: false,
                    detail: Some("waiting for PC shroom node on tailnet".into()),
                });
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
}

/// Wait for the node to be up: the app that serves it may start a moment
/// after this one, and a session shared is worth ten seconds of trying.
async fn reach(addr: std::net::SocketAddr) -> Option<Mesh> {
    for _ in 0..100 {
        if let Ok(mesh) = Mesh::connect(addr).await {
            return Some(mesh);
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    None
}

fn unfollow(
    key: &str,
    followed: &mut HashSet<String>,
    tasks: &mut HashMap<String, Vec<tokio::task::AbortHandle>>,
    synced: &mut HashMap<String, Synced>,
) {
    followed.remove(key);
    synced.remove(key);
    if let Some(handles) = tasks.remove(key) {
        for handle in handles {
            handle.abort();
        }
    }
}

/// Follow a session from zero: its transcript and its log, each folded, each
/// marked done once the entries that existed when we subscribed are read.
const TRIM_FROM: u64 = 16;

fn follow(
    mesh: &Mesh,
    updates: &UnboundedSender<(String, Update)>,
    followed: &mut HashSet<String>,
    tasks: &mut HashMap<String, Vec<tokio::task::AbortHandle>>,
    key: &str,
    origin: &str,
    initial_cmd_seen: Option<u64>,
    with_view: bool,
) {
    if !followed.insert(key.to_string()) {
        return;
    }
    let mut handles = Vec::with_capacity(4);
    if with_view {
        let mesh = mesh.clone();
        let updates = updates.clone();
        let key = key.to_string();
        handles.push(
            tokio::spawn(async move {
                let stream = mesh.view(&key);
                let len = loop {
                    match stream.len().await {
                        Ok(n) => break n,
                        Err(_) => tokio::time::sleep(std::time::Duration::from_millis(100)).await,
                    }
                };
                let mut text = String::new();
                let mut seen = 0u64;
                if len == 0 {
                    let _ = updates.send((key.clone(), Update::Text(String::new(), true, None)));
                }
                loop {
                    let mut lines = loop {
                        match stream.watch(seen).await {
                            Ok(lines) => break lines,
                            Err(_) => {
                                tokio::time::sleep(std::time::Duration::from_millis(100)).await
                            }
                        }
                    };
                    while let Some((at, line)) = lines.recv().await {
                        if let Ok(op) = serde_json::from_str::<View>(&line) {
                            op.apply(&mut text);
                        }
                        seen = at + 1;
                        // Fold initial replay locally instead of cloning the whole
                        // transcript into the unbounded channel on every entry.
                        if seen >= len {
                            let _ = updates
                                .send((key.clone(), Update::Text(text.clone(), true, Some(at))));
                        }
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            })
            .abort_handle(),
        );
    }
    {
        let mesh = mesh.clone();
        let updates = updates.clone();
        let key = key.to_string();
        handles.push(
            tokio::spawn(async move {
                let stream = mesh.log(&key);
                let len = loop {
                    match stream.len().await {
                        Ok(n) => break n,
                        Err(_) => tokio::time::sleep(std::time::Duration::from_millis(100)).await,
                    }
                };
                let mut lines = {
                    let mut attempt = 0;
                    loop {
                        match stream.watch(0).await {
                            Ok(lines) => break lines,
                            Err(_) if attempt < 100 => {
                                attempt += 1;
                                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                            }
                            Err(_) => return,
                        }
                    }
                };
                let mut records = Vec::new();
                let mut seen = 0u64;
                let mut last_rewrite: Option<u64> = None;
                let mut trimmed_replay = !with_view;
                if len == 0 {
                    let _ = updates.send((key.clone(), Update::Records(Vec::new(), true, None)));
                }
                loop {
                    while let Some((at, line)) = lines.recv().await {
                        if let Ok(record) = serde_json::from_str::<Record>(&line) {
                            if matches!(record, Record::Rewrite { .. }) {
                                last_rewrite = Some(at);
                            }
                            apply_record(&mut records, record);
                        }
                        seen = at + 1;
                        // Fold rewrites and initial replay locally: cloning an
                        // unfolded log on every entry turns N rewrites into O(N^2)
                        // heap queued in the unbounded channel.
                        if seen >= len {
                            if !trimmed_replay {
                                trimmed_replay = true;
                                if let Some(rw) = last_rewrite.filter(|rw| *rw >= TRIM_FROM)
                                    && stream.first().await.ok().is_some_and(|first| first < rw)
                                {
                                    let _ = stream.trim(rw).await;
                                }
                            }
                            let _ = updates.send((
                                key.clone(),
                                Update::Records(records.clone(), true, Some(at)),
                            ));
                        }
                    }
                    let Ok(next) = stream.watch(seen).await else {
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        continue;
                    };
                    lines = next;
                }
            })
            .abort_handle(),
        );
    }
    // The live tail uses a memory-only ephemeral stream: works over outbound
    // QUIC relays without Raft `_subs` leases, and replays only the single
    // newest frame if a viewer opens mid-run.
    {
        let mesh = mesh.clone();
        let updates = updates.clone();
        let key = key.to_string();
        let origin = origin.to_string();
        handles.push(
            tokio::spawn(async move {
                let stream = mesh
                    .db()
                    .stream::<LiveFrame>(&live_name(&key))
                    .type_tag(LIVE_TAG)
                    .ephemeral();
                let mut seen = loop {
                    match stream.len().await {
                        Ok(n) => break n.saturating_sub(1),
                        Err(_) => tokio::time::sleep(std::time::Duration::from_millis(200)).await,
                    }
                };
                loop {
                    let Ok(mut lines) = stream.watch(seen).await else {
                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                        continue;
                    };
                    while let Some((at, frame)) = lines.recv().await {
                        seen = at + 1;
                        if frame.origin != origin {
                            let _ = updates.send((key.clone(), Update::Live(frame.text)));
                        }
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
            })
            .abort_handle(),
        );
    }
    // Remote turn commands (prompt/abort): start at the current stream length
    // so commands from before this process started are never re-executed on
    // restart, and ignore commands echoed back from our own `origin`.
    {
        let mesh = mesh.clone();
        let updates = updates.clone();
        let key = key.to_string();
        let origin = origin.to_string();
        handles.push(
            tokio::spawn(async move {
                let stream = mesh.cmd(&key);
                let mut seen = match initial_cmd_seen {
                    Some(n) => n,
                    None => loop {
                        match stream.len().await {
                            Ok(n) => break n,
                            Err(_) => {
                                tokio::time::sleep(std::time::Duration::from_millis(100)).await
                            }
                        }
                    },
                };
                loop {
                    let Ok(mut lines) = stream.watch(seen).await else {
                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                        continue;
                    };
                    while let Some((at, line)) = lines.recv().await {
                        seen = at + 1;
                        if let Ok(cmd) = serde_json::from_str::<TurnCommand>(&line) {
                            let sender = match &cmd {
                                TurnCommand::Prompt { from, .. } | TurnCommand::Abort { from } => {
                                    from.as_str()
                                }
                            };
                            if sender != origin {
                                let _ = updates.send((key.clone(), Update::Command(cmd)));
                            }
                        }
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
            })
            .abort_handle(),
        );
    }
    tasks.insert(key.to_string(), handles);
}

/// Fold one record into `out`: a rewrite replaces everything before it, and a
/// seed fills an empty conversation or extends an exact prefix.
fn apply_record(out: &mut Vec<Record>, record: Record) {
    match record {
        Record::Rewrite { records } => {
            out.clear();
            for record in records {
                apply_record(out, record);
            }
        }
        Record::Seed { records } => {
            let mut seeded = Vec::new();
            for record in records {
                apply_record(&mut seeded, record);
            }
            let was = transcript::messages(out);
            let now = transcript::messages(&seeded);
            if was.is_empty() || (now.len() > was.len() && now.starts_with(&was)) {
                *out = seeded;
            }
        }
        other => out.push(other),
    }
}

/// A log with each rewrite applied: a rewrite replaces every record before it.
fn fold_records(records: &[Record]) -> Vec<Record> {
    let mut out = Vec::new();
    for record in records {
        apply_record(&mut out, record.clone());
    }
    out
}

/// Queue a local body or startup snapshot until the stream replay is done.
async fn take_body(
    mesh: &Mesh,
    key: &str,
    synced: &mut HashMap<String, Synced>,
    heard: &Sender<Heard>,
    text: String,
    seed: bool,
) {
    let state = synced.entry(key.to_string()).or_default();
    if !state.text_done {
        match state.pending_text.clone() {
            Some((old, true)) => {
                let is_seed = seed || text.starts_with(&old);
                state.pending_text = Some((text, is_seed));
            }
            Some((_, false)) if seed => {}
            _ => state.pending_text = Some((text, seed)),
        }
        return;
    }
    if !settle_body(mesh, key, state, heard, text.clone(), seed).await {
        state.pending_text = Some((text, seed));
    }
}

/// Queue a local log or startup snapshot until the stream replay is done.
async fn take_records(
    mesh: &Mesh,
    key: &str,
    synced: &mut HashMap<String, Synced>,
    heard: &Sender<Heard>,
    records: Vec<Record>,
    seed: bool,
) {
    let state = synced.entry(key.to_string()).or_default();
    if !state.records_done {
        match state.pending_records.clone() {
            Some((old, true)) => {
                let was = transcript::messages(&fold_records(&old));
                let now = transcript::messages(&fold_records(&records));
                let is_seed = seed || (now.len() > was.len() && now.starts_with(&was));
                state.pending_records = Some((records, is_seed));
            }
            Some((_, false)) if seed => {}
            _ => state.pending_records = Some((records, seed)),
        }
        return;
    }
    if !settle_records(mesh, key, state, heard, records.clone(), seed).await {
        state.pending_records = Some((records, seed));
    }
}

/// Put a body on the stream. A startup snapshot only extends what is there;
/// if the stream has already moved past it, the stream is what the app sees.
async fn settle_body(
    mesh: &Mesh,
    key: &str,
    state: &mut Synced,
    heard: &Sender<Heard>,
    text: String,
    seed: bool,
) -> bool {
    let before = state.text.clone().unwrap_or_default();
    let result = if seed {
        if before == text {
            state.text_remote = false;
            return true;
        }
        if !before.is_empty() && !text.starts_with(&before) {
            let _ = heard.send(Heard::Body {
                key: key.to_string(),
                text: before,
            });
            state.local_text = None;
            state.text_remote = false;
            return true;
        }
        publish_seed(mesh, key, &text).await
    } else {
        publish_text(mesh, key, &before, &text).await
    };
    match result {
        Ok(entry) => {
            if let Some(entry) = entry {
                state.own.insert(entry);
                state.last_own = Some(state.last_own.map_or(entry, |last| last.max(entry)));
                state.local_text = Some(text.clone());
            } else {
                state.local_text = None;
            }
            state.text = Some(text);
            state.text_remote = false;
            true
        }
        Err(_) => {
            state.local_text = Some(text);
            false
        }
    }
}

/// The log counterpart of settle_body: compare the conversation, not
/// the raw record envelopes, and never rewind a stream with a startup copy.
async fn settle_records(
    mesh: &Mesh,
    key: &str,
    state: &mut Synced,
    heard: &Sender<Heard>,
    records: Vec<Record>,
    seed: bool,
) -> bool {
    if seed {
        let was = transcript::messages(&state.records);
        let now = transcript::messages(&fold_records(&records));
        if was == now {
            state.records_remote = false;
            return true;
        }
        if !was.is_empty() && !now.starts_with(&was) {
            let _ = heard.send(Heard::Log {
                key: key.to_string(),
                records: state.records.clone(),
            });
            state.records_remote = false;
            return true;
        }
    }
    let before = state.records.clone();
    let result = if seed {
        publish_seed_records(mesh, key, &records).await
    } else {
        publish_records(mesh, key, &before, &records).await
    };
    match result {
        Ok(entries) => {
            state.own_records.extend(entries);
            state.records = fold_records(&records);
            state.records_remote = false;
            true
        }
        Err(_) => false,
    }
}

/// Append a startup snapshot with conditional semantics: it only fills an
/// empty transcript or extends an exact prefix. Two apps starting together
/// both write their snapshot and the stream still reads once.
async fn publish_seed(mesh: &Mesh, key: &str, text: &str) -> Result<Option<u64>, String> {
    if text.is_empty() {
        return Ok(None);
    }
    mesh.append_view(
        key,
        &View::Seed {
            text: text.to_string(),
        },
    )
    .await
    .map(Some)
    .map_err(|e| e.to_string())
}

/// The entry this appended, when it appended one.
async fn publish_text(
    mesh: &Mesh,
    key: &str,
    before: &str,
    after: &str,
) -> Result<Option<u64>, String> {
    if before == after {
        return Ok(None);
    }
    let is_set;
    let op = match after.strip_prefix(before) {
        Some(more) => {
            is_set = false;
            View::Append {
                text: more.to_string(),
            }
        }
        None => {
            is_set = true;
            View::Set {
                text: after.to_string(),
            }
        }
    };
    let idx = mesh
        .append_view(key, &op)
        .await
        .map_err(|e| e.to_string())?;
    if is_set && idx >= TRIM_FROM {
        let _ = mesh.view(key).trim(idx).await;
    }
    Ok(Some(idx))
}

/// Append a startup conversation snapshot conditionally, so two apps
/// opening the same log together do not duplicate its records.
async fn publish_seed_records(
    mesh: &Mesh,
    key: &str,
    records: &[Record],
) -> Result<Vec<u64>, String> {
    if records.is_empty() {
        return Ok(Vec::new());
    }
    let record = Record::Seed {
        records: records.to_vec(),
    };
    mesh.append(key, std::slice::from_ref(&record))
        .await
        .map_err(|e| e.to_string())
}

async fn publish_records(
    mesh: &Mesh,
    key: &str,
    before: &[Record],
    after: &[Record],
) -> Result<Vec<u64>, String> {
    let before = fold_records(before);
    let after_fold = fold_records(after);
    if before == after_fold {
        return Ok(Vec::new());
    }
    let was = transcript::messages(&before);
    let now = transcript::messages(&after_fold);
    // Metadata-only differences, or a cross-app rewrite of the same
    // conversation, are not a new conversation: don't append anything.
    if was == now {
        return Ok(Vec::new());
    }
    // Only append what is new when the old conversation is an exact prefix
    // of the new one. Compare the folded conversational messages, so a
    // rewrite already in the stream does not force another rewrite on every
    // save.
    if after == after_fold && now.len() > was.len() && now.starts_with(&was) {
        let mut split = 0usize;
        let mut count = 0usize;
        if was.is_empty() {
            split = 0;
        } else {
            let mut aligned = false;
            for (i, record) in after_fold.iter().enumerate() {
                count += transcript::messages(std::slice::from_ref(record)).len();
                if count >= was.len() {
                    split = i + 1;
                    aligned = count == was.len();
                    break;
                }
            }
            if !aligned {
                return rewrite(mesh, key, after).await;
            }
        }
        let tail = &after_fold[split..];
        if !tail.is_empty() {
            return mesh.append(key, tail).await.map_err(|e| e.to_string());
        }
    }
    rewrite(mesh, key, after).await
}

async fn rewrite(mesh: &Mesh, key: &str, after: &[Record]) -> Result<Vec<u64>, String> {
    let rewrite = Record::Rewrite {
        records: after.to_vec(),
    };
    let indices = mesh
        .append(key, &[rewrite])
        .await
        .map_err(|e| e.to_string())?;
    if let Some(&idx) = indices.first()
        && idx >= TRIM_FROM
    {
        let _ = mesh.log(key).trim(idx).await;
    }
    Ok(indices)
}
