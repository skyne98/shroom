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

use crate::{Announce, AppStore, Merge, Mesh};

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
    /// Zero configuration: discover this machine on Tailscale, join an
    /// existing Shroom node on the tailnet, or serve one here. The log lives
    /// in this directory.
    Tailnet(std::path::PathBuf),
}

enum At {
    Ready(Mesh),
    Serve(std::net::SocketAddr, std::path::PathBuf),
    Join(std::net::SocketAddr),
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
    /// The session's transcript now reads exactly this.
    Body { key: String, text: String },
    /// The conversation the model sees is exactly these records.
    Log { key: String, records: Vec<Record> },
    /// Publish this app-state key's latest local envelope to the mesh.
    PublishState { key: String },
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
    /// App-wide state (settings, extensions, images, keys) changed.
    State { key: String, value: Option<String> },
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
        Link::spawn(At::Ready(mesh), keys, None)
    }

    /// Sync sessions and the app's shared key/value state.
    pub fn start_shared(mesh: Mesh, keys: Vec<String>, app: AppStore) -> Link {
        Link::spawn(At::Ready(mesh), keys, Some(app))
    }

    /// Sync in the background from a mesh of this app's own, or from another
    /// app's. Never blocks: the node, or the connection, is made on the sync
    /// thread, and what is published before it is up waits in the channel.
    pub fn open(at: Where, keys: Vec<String>) -> Link {
        Link::spawn(
            match at {
                Where::Serve(addr, dir) => At::Serve(addr, dir),
                Where::Join(addr) => At::Join(addr),
                Where::Tailnet(dir) => At::Tailnet(dir),
            },
            keys,
            None,
        )
    }

    /// Open a mesh and replicate the app's shared key/value state as well as
    /// session streams.
    pub fn open_shared(at: Where, keys: Vec<String>, app: AppStore) -> Link {
        Link::spawn(
            match at {
                Where::Serve(addr, dir) => At::Serve(addr, dir),
                Where::Join(addr) => At::Join(addr),
                Where::Tailnet(dir) => At::Tailnet(dir),
            },
            keys,
            Some(app),
        )
    }

    fn spawn(at: At, keys: Vec<String>, app: Option<AppStore>) -> Link {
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
                    let mut platform = None;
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
                        At::Tailnet(dir) => {
                            let opened = tailnet_app(dir).await;
                            let mesh = Mesh::at(opened.mycelium().clone());
                            platform = Some(opened);
                            mesh
                        }
                    };
                    sync(mesh, keys, app, asking, telling).await;
                    drop(platform);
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
    /// The whole log, whether the replay that produced it is done, and the
    /// entry it came from: `None` is an empty stream.
    Records(Vec<Record>, bool, Option<u64>),
}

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
    /// A body published before the replay: held, then diffed against it.
    pending_text: Option<String>,
    /// The log as the stream holds it, rewrites included, for forwarding.
    raw_records: Vec<Record>,
    /// The folded conversation (a rewrite replaces what came before it).
    records: Vec<Record>,
    records_done: bool,
    own_records: HashSet<u64>,
    records_remote: bool,
    pending_records: Option<Vec<Record>>,
}

const STATE_MAP: &str = "shroom.shared.state";

async fn sync_state(mesh: Mesh, app: AppStore, heard: Sender<Heard>) {
    let shared = mesh.db().map::<String, String>(STATE_MAP);
    let Ok(mut watch) = shared.watch().await else {
        return;
    };
    let entries = shared.entries().await.unwrap_or_default();
    let mut shared_keys = HashSet::new();
    for (key, raw) in entries {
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
        if !shared_keys.contains(&key) {
            let _ = shared.set(&key, &raw).await;
        }
    }
    while let Some((key, value)) = watch.recv().await {
        match value {
            Some(raw) => match app.merge_remote(&key, &raw) {
                Merge::Applied(value) => {
                    let _ = heard.send(Heard::State { key, value });
                }
                Merge::LocalNewer => {
                    if let Ok(Some(local)) = app.raw(&key) {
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

async fn sync(
    mesh: Mesh,
    keys: Vec<String>,
    app: Option<AppStore>,
    mut ask: UnboundedReceiver<Ask>,
    heard: Sender<Heard>,
) {
    if let Some(app) = app.clone() {
        let mesh = mesh.clone();
        let heard = heard.clone();
        tokio::spawn(async move { sync_state(mesh, app, heard).await });
    }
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

    let mut retry = tokio::time::interval(tokio::time::Duration::from_millis(250));
    retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    while let Some(next) = next(&mut ask, &mut update, &mut retry).await {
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
                if let Some(pending) = state.pending_text.clone() {
                    let before = state.text.clone().unwrap_or_default();
                    match publish_text(&mesh, &key, &before, &pending).await {
                        Ok(entry) => {
                            if let Some(entry) = entry {
                                state.own.insert(entry);
                            }
                            state.text = Some(pending);
                            state.pending_text = None;
                            state.text_remote = false;
                        }
                        Err(_) => {
                            // Kept for the retry tick; the diff must not be
                            // lost just because the node blinked.
                            state.pending_text = Some(pending);
                        }
                    }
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
                state.records = fold_records(&records);
                state.raw_records = records;
                state.records_done = done;
                if let Some(at) = at
                    && !state.own_records.contains(&at)
                {
                    state.records_remote = true;
                }
                if !done {
                    continue;
                }
                if let Some(pending) = state.pending_records.clone() {
                    let before = state.records.clone();
                    match publish_records(&mesh, &key, &before, &pending).await {
                        Ok(entries) => {
                            state.own_records.extend(entries);
                            state.records = fold_records(&pending);
                            state.raw_records = pending;
                            state.pending_records = None;
                            state.records_remote = false;
                        }
                        Err(_) => state.pending_records = Some(pending),
                    }
                    continue;
                }
                if state.records_remote {
                    let records = state.raw_records.clone();
                    let _ = heard.send(Heard::Log { key, records });
                    state.records_remote = false;
                }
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
                match publish_text(&mesh, &key, &before, &text).await {
                    Ok(entry) => {
                        if let Some(entry) = entry {
                            state.own.insert(entry);
                        }
                        state.text = Some(text);
                    }
                    Err(_) => state.pending_text = Some(text),
                }
            }
            Next::Ask(Ask::Log { key, records }) => {
                let state = synced.entry(key.clone()).or_default();
                if !state.records_done {
                    state.pending_records = Some(records);
                    continue;
                }
                let before = state.records.clone();
                match publish_records(&mesh, &key, &before, &records).await {
                    Ok(entries) => {
                        state.own_records.extend(entries);
                        state.records = fold_records(&records);
                        state.raw_records = records;
                    }
                    Err(_) => state.pending_records = Some(records),
                }
            }
            Next::Ask(Ask::PublishState { key }) => {
                if let Some(app) = app.as_ref()
                    && let Ok(Some(raw)) = app.raw(&key)
                {
                    let shared = mesh.db().map::<String, String>(STATE_MAP);
                    let _ = shared.set(&key, &raw).await;
                }
            }
            Next::Retry => flush_pending(&mesh, &mut synced).await,
        }
    }
}

enum Next {
    Update(String, Update),
    Ask(Ask),
    Retry,
}

/// Retry snapshots whose publish failed: nothing is advanced locally until
/// the stream accepted it, so the next diff still sees what is missing.
async fn flush_pending(mesh: &Mesh, synced: &mut HashMap<String, Synced>) {
    for (key, state) in synced.iter_mut() {
        if state.text_done
            && let Some(pending) = state.pending_text.clone()
        {
            let before = state.text.clone().unwrap_or_default();
            if let Ok(entry) = publish_text(mesh, key, &before, &pending).await {
                if let Some(entry) = entry {
                    state.own.insert(entry);
                }
                state.text = Some(pending);
                state.pending_text = None;
                state.text_remote = false;
            }
        }
        if state.records_done
            && let Some(pending) = state.pending_records.clone()
        {
            let before = state.records.clone();
            if let Ok(entries) = publish_records(mesh, key, &before, &pending).await {
                state.own_records.extend(entries);
                state.records = fold_records(&pending);
                state.raw_records = pending;
                state.pending_records = None;
                state.records_remote = false;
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
        announced = update.recv() => announced.map(|(key, update)| Next::Update(key, update)),
        asked = ask.recv() => asked.map(Next::Ask),
        _ = retry.tick() => Some(Next::Retry),
    }
}

/// Zero-configuration tailnet sync: Shroom opens itself as a Mycelium app.
/// Mycelium discovers this machine on Tailscale, joins an existing Shroom
/// node, or serves one. Wait for Tailscale to be logged in; until then Shroom
/// stays local and retries.
async fn tailnet_app(dir: std::path::PathBuf) -> mycelium::App {
    loop {
        match mycelium::App::open_in("shroom", &dir).await {
            Ok(app) => return app,
            Err(_) => tokio::time::sleep(tokio::time::Duration::from_secs(2)).await,
        }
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
                        Err(_) => tokio::time::sleep(std::time::Duration::from_millis(100)).await,
                    }
                };
                while let Some((at, line)) = lines.recv().await {
                    if let Ok(op) = serde_json::from_str::<View>(&line) {
                        op.apply(&mut text);
                    }
                    seen = at + 1;
                    let _ = updates.send((
                        key.clone(),
                        Update::Text(text.clone(), seen >= len, Some(at)),
                    ));
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        });
    }
    {
        let mesh = mesh.clone();
        let updates = updates.clone();
        let key = key.to_string();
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
            if len == 0 {
                let _ = updates.send((key.clone(), Update::Records(Vec::new(), true, None)));
            }
            loop {
                while let Some((at, line)) = lines.recv().await {
                    if let Ok(record) = serde_json::from_str::<Record>(&line) {
                        records.push(record);
                    }
                    seen = at + 1;
                    let _ = updates.send((
                        key.clone(),
                        Update::Records(records.clone(), seen >= len, Some(at)),
                    ));
                }
                let Ok(next) = stream.watch(seen).await else {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    continue;
                };
                lines = next;
            }
        });
    }
}

/// A log with each rewrite applied: a rewrite replaces every record before it.
fn fold_records(records: &[Record]) -> Vec<Record> {
    let mut out = Vec::new();
    for record in records {
        match record {
            Record::Rewrite { records } => out = fold_records(records),
            other => out.push(other.clone()),
        }
    }
    out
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
    let op = match after.strip_prefix(before) {
        Some(more) => View::Append {
            text: more.to_string(),
        },
        None => View::Set {
            text: after.to_string(),
        },
    };
    mesh.append_view(key, &op)
        .await
        .map(Some)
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
    mesh.append(key, &[rewrite])
        .await
        .map_err(|e| e.to_string())
}
