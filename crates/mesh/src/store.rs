//! Sessions stored in mycelium instead of files.
//!
//! Every project has one mycelium map holding its slots (`<doc>.doc`,
//! `<doc>.json`, `<doc>.live`, `<doc>.log`, `<doc>.shared`, `<doc>.model`).
//! A durable local node
//! (`Mycelium::local_at`) is always running for the app; mesh sync, when
//! configured, mirrors the same session streams between apps.

use std::path::Path;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};

use mycelium::Mycelium;
use shroom_backend::store::{Slot, Store};
use shroom_core::DocId;

enum Job {
    Get {
        map: String,
        key: String,
        reply: Sender<Option<String>>,
    },
    Set {
        map: String,
        key: String,
        value: String,
        reply: Sender<Result<(), String>>,
    },
    Remove {
        map: String,
        key: String,
        reply: Sender<Result<(), String>>,
    },
    RemoveMany {
        map: String,
        keys: Vec<String>,
        reply: Sender<Result<(), String>>,
    },
    Compact {
        map: String,
        reply: Sender<Result<(), String>>,
    },
    Entries {
        map: String,
        reply: Sender<Result<Vec<(String, String)>, String>>,
    },
    Keys {
        map: String,
        reply: Sender<Result<Vec<String>, String>>,
    },
}

/// The app's durable local mycelium node. Cloning shares one thread and one
/// node; the thread is joined when the last handle is dropped.
#[derive(Clone)]
pub struct Local {
    inner: Arc<Inner>,
}

struct Inner {
    jobs: Mutex<Option<Sender<Job>>>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    dirty: Mutex<Vec<String>>,
}

impl Inner {
    fn send(&self, job: Job) -> Result<(), String> {
        let tx = self
            .jobs
            .lock()
            .map_err(|_| "local node lock poisoned".to_string())?
            .clone()
            .ok_or_else(|| "local node is closed".to_string())?;
        tx.send(job).map_err(|e| e.to_string())
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Ok(mut jobs) = self.jobs.lock() {
            *jobs = None;
        }
        if let Ok(mut thread) = self.thread.lock()
            && let Some(thread) = thread.take()
        {
            let _ = thread.join();
        }
    }
}

impl Local {
    /// Open or create the durable local node under `dir`.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, String> {
        let dir = dir.as_ref().to_path_buf();
        let (jobs, rx) = mpsc::channel::<Job>();
        let (ready, started) = mpsc::channel::<Result<(), String>>();
        let thread = std::thread::Builder::new()
            .name("shroom-mycelium".into())
            .spawn(move || {
                let built = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(1)
                    .enable_all()
                    .build()
                    .map_err(|err| err.to_string());
                let (rt, db) = match built {
                    Ok(rt) => match rt.block_on(async { Mycelium::local_at(dir) }) {
                        Ok(db) => (rt, db),
                        Err(err) => {
                            let _ = ready.send(Err(err.to_string()));
                            return;
                        }
                    },
                    Err(err) => {
                        let _ = ready.send(Err(err));
                        return;
                    }
                };
                if ready.send(Ok(())).is_err() {
                    return;
                }
                while let Ok(job) = rx.recv() {
                    rt.block_on(async {
                        match job {
                            Job::Get { map, key, reply } => {
                                let m = db.map::<String, String>(&map);
                                let value = m.get(&key).await.ok().flatten();
                                let _ = reply.send(value);
                            }
                            Job::Set {
                                map,
                                key,
                                value,
                                reply,
                            } => {
                                let m = db.map::<String, String>(&map);
                                let result = m.set(&key, &value).await.map_err(|e| e.to_string());
                                let _ = reply.send(result);
                            }
                            Job::Remove { map, key, reply } => {
                                let m = db.map::<String, String>(&map);
                                let result = m.remove(&key).await.map_err(|e| e.to_string());
                                let _ = reply.send(result);
                            }
                            Job::RemoveMany { map, keys, reply } => {
                                let m = db.map::<String, String>(&map);
                                let result = m.remove_many(&keys).await.map_err(|e| e.to_string());
                                let _ = reply.send(result);
                            }
                            Job::Compact { map, reply } => {
                                let m = db.map::<String, String>(&map);
                                let result = m.compact().await.map_err(|e| e.to_string());
                                let _ = reply.send(result);
                            }
                            Job::Entries { map, reply } => {
                                let m = db.map::<String, String>(&map);
                                let result = m.entries().await.map_err(|e| e.to_string());
                                let _ = reply.send(result);
                            }
                            Job::Keys { map, reply } => {
                                let m = db.map::<String, String>(&map);
                                let result = m.keys().await.map_err(|e| e.to_string());
                                let _ = reply.send(result);
                            }
                        }
                    });
                }
            })
            .map_err(|e| e.to_string())?;
        let started = started
            .recv()
            .map_err(|_| "local node stopped during startup".to_string())?;
        if let Err(err) = started {
            let _ = thread.join();
            return Err(err);
        }
        Ok(Self {
            inner: Arc::new(Inner {
                jobs: Mutex::new(Some(jobs)),
                thread: Mutex::new(Some(thread)),
                dirty: Mutex::new(Vec::new()),
            }),
        })
    }

    /// The store for one project. The project's path is hashed into a stable
    /// map name, so two projects never share their document ids.
    pub fn store(&self, project: impl AsRef<Path>) -> SessionStore {
        SessionStore {
            inner: self.inner.clone(),
            map: map_name(project.as_ref()),
        }
    }
}

/// One project's slots in a mycelium map. Implements the synchronous
/// `Store` seam: every call is answered by the node before returning.
#[derive(Clone)]
pub struct SessionStore {
    inner: Arc<Inner>,
    map: String,
}

impl SessionStore {
    pub fn read_checked(&self, doc: DocId, slot: Slot) -> Result<Option<String>, String> {
        let (tx, rx) = mpsc::channel();
        self.inner
            .send(Job::Get {
                map: self.map.clone(),
                key: slot_key(doc, slot),
                reply: tx,
            })
            .map_err(|e| e.to_string())?;
        rx.recv().map_err(|e| e.to_string())
    }

    pub fn write_checked(&self, doc: DocId, slot: Slot, text: &str) -> Result<(), String> {
        let (tx, rx) = mpsc::channel();
        self.inner
            .send(Job::Set {
                map: self.map.clone(),
                key: slot_key(doc, slot),
                value: text.to_string(),
                reply: tx,
            })
            .map_err(|e| e.to_string())?;
        rx.recv().map_err(|e| e.to_string())??;
        Ok(())
    }

    pub fn remove_checked(&self, doc: DocId, slot: Slot) -> Result<(), String> {
        let (tx, rx) = mpsc::channel();
        self.inner
            .send(Job::Remove {
                map: self.map.clone(),
                key: slot_key(doc, slot),
                reply: tx,
            })
            .map_err(|e| e.to_string())?;
        rx.recv().map_err(|e| e.to_string())?
    }

    /// Read a raw key in this project's map (chunked document bodies).
    pub fn read_key(&self, key: &str) -> Option<String> {
        let (tx, rx) = mpsc::channel();
        self.inner
            .send(Job::Get {
                map: self.map.clone(),
                key: key.to_string(),
                reply: tx,
            })
            .ok()?;
        rx.recv().ok().flatten()
    }

    /// Write a raw key in this project's map.
    pub fn write_key(&self, key: &str, text: &str) -> Result<(), String> {
        let (tx, rx) = mpsc::channel();
        self.inner
            .send(Job::Set {
                map: self.map.clone(),
                key: key.to_string(),
                value: text.to_string(),
                reply: tx,
            })
            .map_err(|e| e.to_string())?;
        rx.recv().map_err(|e| e.to_string())??;
        Ok(())
    }

    /// Remove a raw key from this project's map.
    pub fn remove_key(&self, key: &str) -> Result<(), String> {
        let (tx, rx) = mpsc::channel();
        self.inner
            .send(Job::Remove {
                map: self.map.clone(),
                key: key.to_string(),
                reply: tx,
            })
            .map_err(|e| e.to_string())?;
        rx.recv().map_err(|e| e.to_string())?
    }

    /// All keys and values in this project's map: used for migration.
    pub fn entries(&self) -> Result<Vec<(String, String)>, String> {
        let (tx, rx) = mpsc::channel();
        self.inner
            .send(Job::Entries {
                map: self.map.clone(),
                reply: tx,
            })
            .map_err(|e| e.to_string())?;
        rx.recv().map_err(|e| e.to_string())?
    }

    /// All keys in this project's map without cloning values.
    pub fn keys(&self) -> Result<Vec<String>, String> {
        let (tx, rx) = mpsc::channel();
        self.inner
            .send(Job::Keys {
                map: self.map.clone(),
                reply: tx,
            })
            .map_err(|e| e.to_string())?;
        rx.recv().map_err(|e| e.to_string())?
    }
}

impl Store for SessionStore {
    fn read(&self, doc: DocId, slot: Slot) -> Option<String> {
        self.read_checked(doc, slot).ok().flatten()
    }

    fn write(&self, doc: DocId, slot: Slot, text: &str) {
        if let Err(err) = self.write_checked(doc, slot, text) {
            eprintln!(
                "shroom: could not save session {doc} ({}): {err}",
                slot.extension()
            );
        }
    }

    fn remove(&self, doc: DocId, slot: Slot) {
        if let Err(err) = self.remove_checked(doc, slot) {
            eprintln!(
                "shroom: could not remove session {doc} ({}): {err}",
                slot.extension()
            );
        }
    }

    fn docs(&self, slot: Slot) -> Vec<DocId> {
        let suffix = format!(".{}", slot.extension());
        let mut found: Vec<DocId> = self
            .keys()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|key| {
                let doc = key.strip_suffix(&suffix)?;
                doc.parse::<DocId>().ok()
            })
            .collect();
        found.sort_unstable();
        found
    }

    fn used(&self, doc: DocId) -> Option<std::time::SystemTime> {
        let (tx, rx) = mpsc::channel();
        self.inner
            .send(Job::Get {
                map: self.map.clone(),
                key: used_key(doc),
                reply: tx,
            })
            .ok()?;
        let text = rx.recv().ok()??;
        let millis = text.parse::<u64>().ok()?;
        Some(std::time::UNIX_EPOCH + std::time::Duration::from_millis(millis))
    }

    fn set_used(&self, doc: DocId, at: std::time::SystemTime) {
        let millis = at
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let (tx, rx) = mpsc::channel();
        if self
            .inner
            .send(Job::Set {
                map: self.map.clone(),
                key: used_key(doc),
                value: millis.to_string(),
                reply: tx,
            })
            .is_ok()
        {
            let _ = rx.recv();
        }
    }

    fn remove_used(&self, doc: DocId) {
        let _ = self.remove_key(&used_key(doc));
    }
}

fn slot_key(doc: DocId, slot: Slot) -> String {
    format!("{doc}.{}", slot.extension())
}

fn used_key(doc: DocId) -> String {
    format!("{doc}.used")
}

/// A stable, short map name for a project path.
fn map_name(project: &Path) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in project.as_os_str().as_encoded_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("shroom.project.{hash:016x}")
}

/// Import any session files the old file-backed store left in `project` and
/// remove them once the mycelium copy is verified. Returns how many slots
/// were imported. Existing mycelium values win.
pub fn migrate_project(local: &Local, project: &Path) -> Result<usize, String> {
    let store = local.store(project);
    let mut imported = 0;

    let conversations = project.join("conversations");
    if let Ok(entries) = std::fs::read_dir(&conversations) {
        let mut legacy_json = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some((stem, ext)) = name.rsplit_once('.') else {
                continue;
            };
            let Ok(doc) = stem.parse::<DocId>() else {
                continue;
            };
            if ext == "json" {
                legacy_json.push((doc, path));
                continue;
            }
            let slot = match ext {
                "live" => Slot::Live,
                "log" => Slot::Log,
                "shared" => Slot::Shared,
                _ => continue,
            };
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            if store.read_checked(doc, slot)?.is_none() {
                store.write_checked(doc, slot, &text)?;
                if store.read_checked(doc, slot)?.as_deref() != Some(text.as_str()) {
                    return Err(format!("could not verify migrated {}", path.display()));
                }
                imported += 1;
            }
            let _ = std::fs::remove_file(&path);
        }
        for (doc, path) in legacy_json {
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            if store.read_checked(doc, Slot::Log)?.is_none() {
                let Some(log) = shroom_backend::transcript::from_conversation_json(&text) else {
                    continue;
                };
                if !log.is_empty() {
                    store.write_checked(doc, Slot::Log, &log)?;
                    if store.read_checked(doc, Slot::Log)?.as_deref() != Some(log.as_str()) {
                        return Err(format!("could not verify migrated {}", path.display()));
                    }
                    imported += 1;
                }
            }
            let _ = std::fs::remove_file(&path);
        }
        let _ = std::fs::remove_dir(&conversations);
    }

    // Upgrade any legacy `<doc>.json` conversation slots already in the map.
    for key in store.keys().unwrap_or_default() {
        let Some(stem) = key.strip_suffix(".json") else {
            continue;
        };
        let Ok(doc) = stem.parse::<DocId>() else {
            continue;
        };
        if store.read_checked(doc, Slot::Log)?.is_none() {
            let Some(text) = store.read_key(&key) else {
                continue;
            };
            let Some(log) = shroom_backend::transcript::from_conversation_json(&text) else {
                continue;
            };
            if !log.is_empty() {
                store.write_checked(doc, Slot::Log, &log)?;
                if store.read_checked(doc, Slot::Log)?.as_deref() != Some(log.as_str()) {
                    return Err(format!("could not verify migrated {key}"));
                }
                imported += 1;
            }
        }
        store.remove_key(&key)?;
    }

    let models = project.join("models");
    if let Ok(entries) = std::fs::read_dir(&models) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(stem) = name.strip_suffix(".json") else {
                continue;
            };
            let Ok(doc) = stem.parse::<DocId>() else {
                continue;
            };
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            if store.read_checked(doc, Slot::Model)?.is_none() {
                store.write_checked(doc, Slot::Model, &text)?;
                if store.read_checked(doc, Slot::Model)?.as_deref() != Some(text.as_str()) {
                    return Err(format!("could not verify migrated {}", path.display()));
                }
                imported += 1;
            }
            let _ = std::fs::remove_file(&path);
        }
        let _ = std::fs::remove_dir(&models);
    }

    if let Ok(entries) = std::fs::read_dir(project) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(stem) = name.strip_suffix(".json") else {
                continue;
            };
            let Ok(doc) = stem.parse::<DocId>() else {
                continue;
            };
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            if serde_json::from_str::<shroom_core::Doc>(&text).is_err() {
                continue;
            }
            if store.read_checked(doc, Slot::Document)?.is_none() {
                store.write_checked(doc, Slot::Document, &text)?;
                if store.read_checked(doc, Slot::Document)?.as_deref() != Some(text.as_str()) {
                    return Err(format!("could not verify migrated {}", path.display()));
                }
                if let Ok(modified) = path.metadata().and_then(|m| m.modified()) {
                    store.set_used(doc, modified);
                }
                imported += 1;
            }
            let _ = std::fs::remove_file(&path);
        }
    }
    Ok(imported)
}

const APP_MAP: &str = "shroom.app";
const LOCAL_MAP: &str = "shroom.local";

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
struct Envelope {
    /// Nanoseconds since the Unix epoch: newest write wins.
    t: u64,
    /// Device that wrote it, to break equal-time ties deterministically.
    d: String,
    /// None is a delete tombstone (kept so offline devices converge).
    v: Option<String>,
}

fn now_nanos() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

/// What happened when a remote envelope met the local one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Merge {
    /// Remote won and was written locally; carries the visible value.
    Applied(Option<String>),
    /// Local is newer and should be published.
    LocalNewer,
    /// Both sides already hold the same write.
    Equal,
}

/// The app's global key/value state, in the durable local mycelium node.
/// Values are strings; `set_bytes`/`get_bytes` base64 them for binary state
/// (extension wasm, images).
#[derive(Clone)]
pub struct AppStore {
    inner: Arc<Inner>,
    device: Arc<str>,
}

impl AppStore {
    pub fn device(&self) -> &str {
        &self.device
    }

    pub fn get_checked(&self, key: &str) -> Result<Option<String>, String> {
        let raw = self.raw(key)?;
        Ok(raw.and_then(|raw| decode_envelope(&raw).and_then(|e| e.v)))
    }

    pub fn get(&self, key: &str) -> Option<String> {
        self.get_checked(key).ok().flatten()
    }

    pub fn set_checked(&self, key: &str, value: &str) -> Result<String, String> {
        let env = Envelope {
            t: now_nanos(),
            d: self.device.to_string(),
            v: Some(value.to_string()),
        };
        let raw = serde_json::to_string(&env).map_err(|e| e.to_string())?;
        self.write_raw(key, &raw)?;
        self.mark_dirty(key);
        Ok(raw)
    }

    pub fn set(&self, key: &str, value: &str) -> Option<String> {
        match self.set_checked(key, value) {
            Ok(raw) => Some(raw),
            Err(err) => {
                eprintln!("shroom: could not save mycelium state {key}: {err}");
                None
            }
        }
    }

    pub fn remove_checked(&self, key: &str) -> Result<String, String> {
        let env = Envelope {
            t: now_nanos(),
            d: self.device.to_string(),
            v: None,
        };
        let raw = serde_json::to_string(&env).map_err(|e| e.to_string())?;
        self.write_raw(key, &raw)?;
        self.mark_dirty(key);
        Ok(raw)
    }

    pub fn remove(&self, key: &str) -> Option<String> {
        self.remove_checked(key).ok()
    }

    pub fn get_bytes(&self, key: &str) -> Option<Vec<u8>> {
        use base64::Engine;
        let text = self.get(key)?;
        base64::engine::general_purpose::STANDARD.decode(text).ok()
    }

    pub fn set_bytes(&self, key: &str, bytes: &[u8]) -> Option<String> {
        use base64::Engine;
        let text = base64::engine::general_purpose::STANDARD.encode(bytes);
        self.set(key, &text)
    }

    pub fn set_bytes_checked(&self, key: &str, bytes: &[u8]) -> Result<String, String> {
        use base64::Engine;
        let text = base64::engine::general_purpose::STANDARD.encode(bytes);
        self.set_checked(key, &text)
    }

    /// Remove several keys in one edit and one flush to disk.
    pub fn remove_many(&self, keys: &[String]) -> Result<(), String> {
        if keys.is_empty() {
            return Ok(());
        }
        let (tx, rx) = mpsc::channel();
        self.inner
            .send(Job::RemoveMany {
                map: APP_MAP.to_string(),
                keys: keys.to_vec(),
                reply: tx,
            })
            .map_err(|e| e.to_string())?;
        rx.recv().map_err(|e| e.to_string())??;
        Ok(())
    }

    /// Drop deleted values from the app map's history.
    pub fn compact(&self) -> Result<(), String> {
        let (tx, rx) = mpsc::channel();
        self.inner
            .send(Job::Compact {
                map: APP_MAP.to_string(),
                reply: tx,
            })
            .map_err(|e| e.to_string())?;
        rx.recv().map_err(|e| e.to_string())??;
        Ok(())
    }

    /// Visible entries (tombstones omitted), sorted by key.
    pub fn entries(&self) -> Result<Vec<(String, String)>, String> {
        let mut out = Vec::new();
        for (key, raw) in self.all_raw()? {
            if let Some(env) = decode_envelope(&raw)
                && let Some(value) = env.v
            {
                out.push((key, value));
            }
        }
        Ok(out)
    }

    pub fn keys_with_prefix(&self, prefix: &str) -> Result<Vec<String>, String> {
        let mut out = Vec::new();
        for key in self.raw_keys()? {
            if key.starts_with(prefix) && self.get(&key).is_some() {
                out.push(key);
            }
        }
        out.sort();
        Ok(out)
    }

    fn raw_keys(&self) -> Result<Vec<String>, String> {
        let (tx, rx) = mpsc::channel();
        self.inner
            .send(Job::Keys {
                map: APP_MAP.to_string(),
                reply: tx,
            })
            .map_err(|e| e.to_string())?;
        rx.recv().map_err(|e| e.to_string())?
    }

    /// Every stored envelope, tombstones included.
    pub fn all_raw(&self) -> Result<Vec<(String, String)>, String> {
        let (tx, rx) = mpsc::channel();
        self.inner
            .send(Job::Entries {
                map: APP_MAP.to_string(),
                reply: tx,
            })
            .map_err(|e| e.to_string())?;
        rx.recv().map_err(|e| e.to_string())?
    }

    pub fn raw(&self, key: &str) -> Result<Option<String>, String> {
        let (tx, rx) = mpsc::channel();
        self.inner
            .send(Job::Get {
                map: APP_MAP.to_string(),
                key: key.to_string(),
                reply: tx,
            })
            .map_err(|e| e.to_string())?;
        rx.recv().map_err(|e| e.to_string())
    }

    fn mark_dirty(&self, key: &str) {
        if let Ok(mut dirty) = self.inner.dirty.lock()
            && !dirty.iter().any(|k| k == key)
        {
            dirty.push(key.to_string());
        }
    }

    /// Keys changed locally since the last drain (remote merges are not
    /// dirty: they are already on the network).
    pub fn take_dirty(&self) -> Vec<String> {
        self.inner
            .dirty
            .lock()
            .map(|mut dirty| std::mem::take(&mut *dirty))
            .unwrap_or_default()
    }

    fn write_raw(&self, key: &str, raw: &str) -> Result<(), String> {
        let (tx, rx) = mpsc::channel();
        self.inner
            .send(Job::Set {
                map: APP_MAP.to_string(),
                key: key.to_string(),
                value: raw.to_string(),
                reply: tx,
            })
            .map_err(|e| e.to_string())?;
        rx.recv().map_err(|e| e.to_string())??;
        Ok(())
    }

    /// Merge a shared-map envelope into the local store.
    pub fn merge_remote(&self, key: &str, raw: &str) -> Merge {
        let Some(remote) = decode_envelope(raw) else {
            return Merge::Equal;
        };
        let local = self
            .raw(key)
            .ok()
            .flatten()
            .and_then(|raw| decode_envelope(&raw));
        match local {
            Some(local) if (local.t, local.d.as_str()) > (remote.t, remote.d.as_str()) => {
                Merge::LocalNewer
            }
            Some(local) if (local.t, local.d.as_str()) == (remote.t, remote.d.as_str()) => {
                Merge::Equal
            }
            _ => {
                let visible = remote.v.clone();
                if self.write_raw(key, raw).is_ok() {
                    Merge::Applied(visible)
                } else {
                    Merge::Equal
                }
            }
        }
    }

    /// Remove a key locally without a tombstone (for a shared-map removal).
    pub fn remote_remove(&self, key: &str) -> Option<Option<String>> {
        let old = self
            .raw(key)
            .ok()
            .flatten()
            .and_then(|raw| decode_envelope(&raw))
            .and_then(|e| e.v);
        let (tx, rx) = mpsc::channel();
        if self
            .inner
            .send(Job::Remove {
                map: APP_MAP.to_string(),
                key: key.to_string(),
                reply: tx,
            })
            .is_ok()
        {
            let _ = rx.recv();
        }
        Some(old)
    }
}

fn decode_envelope(raw: &str) -> Option<Envelope> {
    serde_json::from_str::<Envelope>(raw).ok()
}

impl Local {
    /// This install's device id, kept in the local mycelium node.
    pub fn device(&self) -> String {
        let get = |key: &str| -> Option<String> {
            let (tx, rx) = mpsc::channel();
            self.inner
                .send(Job::Get {
                    map: LOCAL_MAP.to_string(),
                    key: key.to_string(),
                    reply: tx,
                })
                .ok()?;
            rx.recv().ok()?
        };
        if let Some(name) = get("device")
            && !name.is_empty()
            && name.len() <= 32
        {
            return name;
        }
        let name = crate::random_hex();
        let (tx, rx) = mpsc::channel();
        let _ = self.inner.send(Job::Set {
            map: LOCAL_MAP.to_string(),
            key: "device".to_string(),
            value: name.clone(),
            reply: tx,
        });
        let _ = rx.recv();
        name
    }

    /// A local-only value (this device: mesh bootstrap config, etc.).
    pub fn local_get(&self, key: &str) -> Option<String> {
        let (tx, rx) = mpsc::channel();
        self.inner
            .send(Job::Get {
                map: LOCAL_MAP.to_string(),
                key: key.to_string(),
                reply: tx,
            })
            .ok()?;
        rx.recv().ok()?
    }

    pub fn local_set(&self, key: &str, value: &str) -> Result<(), String> {
        let (tx, rx) = mpsc::channel();
        self.inner
            .send(Job::Set {
                map: LOCAL_MAP.to_string(),
                key: key.to_string(),
                value: value.to_string(),
                reply: tx,
            })
            .map_err(|e| e.to_string())?;
        rx.recv().map_err(|e| e.to_string())??;
        Ok(())
    }

    pub fn local_remove(&self, key: &str) -> Result<(), String> {
        let (tx, rx) = mpsc::channel();
        self.inner
            .send(Job::Remove {
                map: LOCAL_MAP.to_string(),
                key: key.to_string(),
                reply: tx,
            })
            .map_err(|e| e.to_string())?;
        rx.recv().map_err(|e| e.to_string())?
    }

    /// The app-wide shared key/value state.
    pub fn app(&self) -> AppStore {
        AppStore {
            inner: self.inner.clone(),
            device: self.device().into(),
        }
    }
}
