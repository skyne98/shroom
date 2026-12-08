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

use shroom_backend::transcript::Record;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

use crate::{Announce, Mesh};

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
}

enum At {
    Ready(Mesh),
    Serve(std::net::SocketAddr, std::path::PathBuf),
    Join(std::net::SocketAddr),
}

/// What the app tells the mesh.
pub enum Ask {
    /// This session is shared: list it for other devices, and follow it.
    Share {
        key: String,
        title: String,
        project: String,
    },
    /// The session's transcript now reads exactly this.
    Body { key: String, text: String },
    /// The conversation the model sees is exactly these records.
    Log { key: String, records: Vec<Record> },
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
    /// The transcript, as every device has it.
    Body { key: String, text: String },
    /// The conversation, as every device has it.
    Log { key: String, records: Vec<Record> },
}

/// The app's end of the mesh: publishing is a send, and `poll` collects what
/// arrived without ever waiting on the network.
pub struct Link {
    ask: UnboundedSender<Ask>,
    heard: std::sync::mpsc::Receiver<Heard>,
}

impl Link {
    /// Sync in the background, following the keys this device shares.
    pub fn start(mesh: Mesh, keys: Vec<String>) -> Link {
        Link::spawn(At::Ready(mesh), keys)
    }

    /// Sync in the background from a mesh of this app's own, or from another
    /// app's. Never blocks: the node, or the connection, is made on the sync
    /// thread, and what is published before it is up waits in the channel.
    pub fn open(at: Where, keys: Vec<String>) -> Link {
        Link::spawn(
            match at {
                Where::Serve(addr, dir) => At::Serve(addr, dir),
                Where::Join(addr) => At::Join(addr),
            },
            keys,
        )
    }

    fn spawn(at: At, keys: Vec<String>) -> Link {
        let (ask, asking) = tokio::sync::mpsc::unbounded_channel();
        let (telling, heard) = std::sync::mpsc::channel();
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
                    let mut node = None;
                    let mesh = match at {
                        At::Ready(mesh) => mesh,
                        At::Serve(addr, dir) => match Mesh::serve(addr, dir).await {
                            Ok((running, mesh)) => {
                                node = Some(running);
                                mesh
                            }
                            // A node already serves this address, on this
                            // device or another: be its client, so two apps
                            // share one config and one log.
                            Err(_) => match reach(addr).await {
                                Some(mesh) => mesh,
                                None => return,
                            },
                        },
                        At::Join(addr) => match reach(addr).await {
                            Some(mesh) => mesh,
                            None => return,
                        },
                    };
                    sync(mesh, keys, asking, telling).await;
                    drop(node);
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

    pub fn body(&self, key: &str, text: &str) {
        let _ = self.ask.send(Ask::Body {
            key: key.into(),
            text: text.into(),
        });
    }

    pub fn log(&self, key: &str, records: &[Record]) {
        let _ = self.ask.send(Ask::Log {
            key: key.into(),
            records: records.to_vec(),
        });
    }

    /// What arrived since the last call. Never blocks.
    pub fn poll(&self) -> Option<Heard> {
        self.heard.try_recv().ok()
    }
}

enum Update {
    Session(Announce),
    /// The whole text, whether the replay that produced it is done, and the
    /// entry it came from: `None` is a stream that had none yet, which is
    /// nothing to tell an app (its own text is the truth until it publishes).
    Text(String, bool, Option<u64>),
    /// The whole log, and whether the replay that produced it is done.
    Records(Vec<Record>, bool),
}

#[derive(Default)]
struct Synced {
    text: Option<String>,
    text_done: bool,
    /// The entries this device appended: they are already its own text, and
    /// applying them back would undo what it wrote since.
    own: HashSet<u64>,
    /// A body published before the replay: held, then diffed against it.
    pending_text: Option<String>,
    records: Vec<Record>,
    records_done: bool,
    pending_records: Option<Vec<Record>>,
}

async fn sync(
    mesh: Mesh,
    keys: Vec<String>,
    mut ask: UnboundedReceiver<Ask>,
    heard: Sender<Heard>,
) {
    let (updates, mut update) = tokio::sync::mpsc::unbounded_channel::<(String, Update)>();
    let mut watched: HashSet<String> = HashSet::new();
    let mut synced: HashMap<String, Synced> = HashMap::new();

    // Sessions announced by any device, this one included.
    {
        let mesh = mesh.clone();
        let updates = updates.clone();
        tokio::spawn(async move {
            let Ok(mut lines) = mesh.sessions().watch(0).await else {
                return;
            };
            while let Some((_, line)) = lines.recv().await {
                if let Ok(announce) = serde_json::from_str::<Announce>(&line) {
                    let _ = updates.send((announce.key.clone(), Update::Session(announce)));
                }
            }
        });
    }
    for key in keys {
        follow(&mesh, &updates, &mut watched, &key);
    }

    while let Some(next) = next(&mut ask, &mut update).await {
        match next {
            Next::Update(_, Update::Session(announce)) => {
                follow(&mesh, &updates, &mut watched, &announce.key);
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
                if !done {
                    continue;
                }
                // A body published before the replay: now it can be diffed
                // against what the stream holds, and it is already on the
                // app's screen — nothing to tell it back.
                if let Some(pending) = state.pending_text.take() {
                    let before = state.text.clone().unwrap_or_default();
                    if let Some(entry) = publish_text(&mesh, &key, &before, &pending).await {
                        state.own.insert(entry);
                    }
                    state.text = Some(pending);
                    continue;
                }
                // A stream with nothing in it yet says nothing about the
                // app's own text, and what this device wrote is already on
                // its screen.
                let Some(at) = at else { continue };
                if !state.own.contains(&at) {
                    let text = state.text.clone().unwrap_or_default();
                    let _ = heard.send(Heard::Body { key, text });
                }
            }
            Next::Update(key, Update::Records(records, done)) => {
                let state = synced.entry(key.clone()).or_default();
                state.records = records;
                state.records_done = done;
                if !done {
                    continue;
                }
                if let Some(pending) = state.pending_records.take() {
                    publish_records(&mesh, &key, &state.records, &pending).await;
                    state.records = pending;
                    continue;
                }
                let records = state.records.clone();
                let _ = heard.send(Heard::Log { key, records });
            }
            Next::Ask(Ask::Share {
                key,
                title,
                project,
            }) => {
                follow(&mesh, &updates, &mut watched, &key);
                let announce = Announce {
                    key,
                    title,
                    project,
                };
                let _ = mesh.announce(&announce).await;
            }
            Next::Ask(Ask::Body { key, text }) => {
                let state = synced.entry(key.clone()).or_default();
                if !state.text_done {
                    state.pending_text = Some(text);
                    continue;
                }
                let before = state.text.clone().unwrap_or_default();
                if let Some(entry) = publish_text(&mesh, &key, &before, &text).await {
                    state.own.insert(entry);
                }
                state.text = Some(text);
            }
            Next::Ask(Ask::Log { key, records }) => {
                let state = synced.entry(key.clone()).or_default();
                if !state.records_done {
                    state.pending_records = Some(records);
                    continue;
                }
                publish_records(&mesh, &key, &state.records, &records).await;
                state.records = records;
            }
        }
    }
}

enum Next {
    Update(String, Update),
    Ask(Ask),
}

/// Whichever comes first: a change from a stream, or a message from the app.
async fn next(
    ask: &mut UnboundedReceiver<Ask>,
    update: &mut UnboundedReceiver<(String, Update)>,
) -> Option<Next> {
    tokio::select! {
        announced = update.recv() => announced.map(|(key, update)| Next::Update(key, update)),
        asked = ask.recv() => asked.map(Next::Ask),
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

/// Follow a session from zero: its transcript and its log, each folded, each
/// marked done once the entries that existed when we subscribed are read.
fn follow(
    mesh: &Mesh,
    updates: &UnboundedSender<(String, Update)>,
    followed: &mut HashSet<String>,
    key: &str,
) {
    if !followed.insert(key.to_string()) {
        return;
    }
    {
        let mesh = mesh.clone();
        let updates = updates.clone();
        let key = key.to_string();
        tokio::spawn(async move {
            let stream = mesh.view(&key);
            let len = stream.len().await.unwrap_or(0);
            let Ok(mut lines) = stream.watch(0).await else {
                return;
            };
            let mut text = String::new();
            let mut seen = 0;
            if len == 0 {
                let _ = updates.send((key.clone(), Update::Text(String::new(), true, None)));
            }
            while let Some((at, line)) = lines.recv().await {
                if let Ok(op) = serde_json::from_str::<View>(&line) {
                    op.apply(&mut text);
                }
                seen += 1;
                let _ = updates.send((
                    key.clone(),
                    Update::Text(text.clone(), seen >= len, Some(at)),
                ));
            }
        });
    }
    {
        let mesh = mesh.clone();
        let updates = updates.clone();
        let key = key.to_string();
        tokio::spawn(async move {
            let stream = mesh.log(&key);
            let len = stream.len().await.unwrap_or(0);
            let Ok(mut lines) = stream.watch(0).await else {
                return;
            };
            let mut records = Vec::new();
            let mut seen = 0;
            if len == 0 {
                let _ = updates.send((key.clone(), Update::Records(Vec::new(), true)));
            }
            while let Some((_, line)) = lines.recv().await {
                if let Ok(record) = serde_json::from_str::<Record>(&line) {
                    records.push(record);
                }
                seen += 1;
                let _ = updates.send((key.clone(), Update::Records(records.clone(), seen >= len)));
            }
        });
    }
}

/// The entry this appended, when it appended one.
async fn publish_text(mesh: &Mesh, key: &str, before: &str, after: &str) -> Option<u64> {
    if before == after {
        return None;
    }
    let op = match after.strip_prefix(before) {
        Some(more) => View::Append {
            text: more.to_string(),
        },
        None => View::Set {
            text: after.to_string(),
        },
    };
    mesh.append_view(key, &op).await.ok()
}

async fn publish_records(mesh: &Mesh, key: &str, before: &[Record], after: &[Record]) {
    let common = before
        .iter()
        .zip(after)
        .take_while(|(was, now)| was == now)
        .count();
    if common == before.len() && after.len() > before.len() {
        let _ = mesh.append(key, &after[common..]).await;
    } else if before != after {
        let rewrite = Record::Rewrite {
            records: after.to_vec(),
        };
        let _ = mesh.append(key, &[rewrite]).await;
    }
}
