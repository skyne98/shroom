//! Lean, async, durable disk storage for shroom.
//!
//! Layout under `<data_dir>/store`:
//! - `app/`: one atomic file per app-wide key (`settings`, `keys`, `limits`,
//!   `ext/<name>.wasm`, `ext-state/<name>`, `agent/<scope>/<id>`, ...).
//! - `projects/<project-segment>/`: one atomic file per session slot
//!   (`<doc>.doc`, `<doc>.log`, `<doc>.live`, `<doc>.model`, `<doc>.used`).
//!
//! Writes go through a single background writer thread with per-path
//! coalescing and an in-memory overlay, so callers never block on fsync and
//! reads always observe the latest queued value immediately. `*_checked`
//! operations and `flush` wait until the writer thread has durably committed
//! the change. Dropping the last handle flushes all remaining writes.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{SystemTime, UNIX_EPOCH};

use shroom_core::DocId;

use crate::store::{Slot, Store};
use crate::write_durably;

#[derive(Clone)]
enum Op {
    Write(Vec<u8>),
    Remove,
}

struct PendingEntry {
    seq: u64,
    op: Op,
}

struct Shared {
    /// Latest uncommitted op per path (read-your-writes overlay).
    pending: HashMap<PathBuf, PendingEntry>,
    /// FIFO of paths to flush; duplicates are skipped if seq already committed.
    queue: VecDeque<(PathBuf, u64)>,
    next_seq: u64,
    /// Highest seq durably completed by the writer thread.
    done_seq: u64,
    /// Last error per seq for `*_checked` callers.
    errors: HashMap<u64, String>,
    closed: bool,
}

struct WriterInner {
    shared: Mutex<Shared>,
    cv: Condvar,
    tx: Option<Sender<()>>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl WriterInner {
    fn new() -> Arc<Self> {
        let (tx, rx) = mpsc::channel();
        let inner = Arc::new(Self {
            shared: Mutex::new(Shared {
                pending: HashMap::new(),
                queue: VecDeque::new(),
                next_seq: 0,
                done_seq: 0,
                errors: HashMap::new(),
                closed: false,
            }),
            cv: Condvar::new(),
            tx: Some(tx),
            thread: Mutex::new(None),
        });
        let worker = Arc::clone(&inner);
        let handle = std::thread::Builder::new()
            .name("shroom-disk".into())
            .spawn(move || writer_loop(worker, rx))
            .expect("shroom: could not spawn disk writer thread");
        if let Ok(mut slot) = inner.thread.lock() {
            *slot = Some(handle);
        }
        inner
    }

    fn enqueue(&self, path: PathBuf, op: Op) -> u64 {
        let seq = {
            let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            st.next_seq += 1;
            let seq = st.next_seq;
            st.pending.insert(path.clone(), PendingEntry { seq, op });
            st.queue.push_back((path, seq));
            seq
        };
        if let Some(tx) = &self.tx {
            let _ = tx.send(());
        }
        seq
    }

    fn wait_for(&self, target: u64) -> Result<(), String> {
        let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        while st.done_seq < target && !st.closed {
            st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        if let Some(err) = st.errors.remove(&target) {
            return Err(err);
        }
        Ok(())
    }

    fn flush(&self) {
        let target = {
            let st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            st.next_seq
        };
        if target > 0 {
            let _ = self.wait_for(target);
        }
    }

    fn read_bytes(&self, path: &Path) -> Option<Vec<u8>> {
        {
            let st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = st.pending.get(path) {
                return match &entry.op {
                    Op::Write(bytes) => Some(bytes.clone()),
                    Op::Remove => None,
                };
            }
        }
        fs::read(path).ok()
    }

    /// Pending paths directly under `dir` with write or remove ops.
    fn pending_under(&self, dir: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let mut added = Vec::new();
        let mut removed = Vec::new();
        for (path, entry) in &st.pending {
            if path.starts_with(dir) {
                match entry.op {
                    Op::Write(_) => added.push(path.clone()),
                    Op::Remove => removed.push(path.clone()),
                }
            }
        }
        (added, removed)
    }
}

impl Drop for WriterInner {
    fn drop(&mut self) {
        self.tx.take();
        if let Ok(mut slot) = self.thread.lock()
            && let Some(handle) = slot.take()
        {
            let _ = handle.join();
        }
    }
}

fn writer_loop(inner: Arc<WriterInner>, rx: Receiver<()>) {
    loop {
        let item = {
            let mut st = inner.shared.lock().unwrap_or_else(|e| e.into_inner());
            st.queue.pop_front().map(|(path, seq)| {
                let op = st.pending.get(&path).and_then(|e| {
                    // Only perform the latest op queued for this path; older
                    // entries are superseded and coalesce into the newer seq.
                    if e.seq == seq {
                        Some(e.op.clone())
                    } else {
                        None
                    }
                });
                (path, seq, op)
            })
        };

        let Some((path, seq, op)) = item else {
            if rx.recv().is_err() {
                // Channel closed: drain anything pushed right before drop, then finish.
                let empty = inner
                    .shared
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .queue
                    .is_empty();
                if empty {
                    let mut st = inner.shared.lock().unwrap_or_else(|e| e.into_inner());
                    st.closed = true;
                    inner.cv.notify_all();
                    return;
                }
            }
            continue;
        };

        let res = match op {
            None => Ok(()),
            Some(Op::Write(bytes)) => write_atomic(&path, &bytes),
            Some(Op::Remove) => remove_atomic(&path),
        };

        {
            let mut st = inner.shared.lock().unwrap_or_else(|e| e.into_inner());
            if let Err(err) = res {
                // Keep bounded error memory: only wait_for callers read errors.
                if st.errors.len() > 256 {
                    st.errors.clear();
                }
                st.errors.insert(seq, err);
            }
            if st.pending.get(&path).is_some_and(|e| e.seq == seq) {
                st.pending.remove(&path);
            }
            if seq > st.done_seq {
                st.done_seq = seq;
            }
            inner.cv.notify_all();
        }
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    write_durably(path, bytes).map_err(|e| e.to_string())
}

fn remove_atomic(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.to_string()),
    }
}

/// The store segment for a project path: its folder name plus a 64-bit FNV-1a
/// hash of the whole path, so two projects that share a folder name keep
/// separate directories.
pub fn project_segment(project: &Path) -> String {
    let raw = project
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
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

/// Root handle for shroom's disk store: owns the shared async writer thread
/// and hands out `AppStore` and per-project `DiskStore` handles.
#[derive(Clone)]
pub struct LocalStore {
    root: PathBuf,
    writer: Arc<WriterInner>,
}

impl LocalStore {
    /// Open (or create) the disk store under `dir` (typically
    /// `<data_dir>/store`).
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self, String> {
        let root = dir.into();
        fs::create_dir_all(root.join("app")).map_err(|e| e.to_string())?;
        fs::create_dir_all(root.join("projects")).map_err(|e| e.to_string())?;
        Ok(Self {
            root,
            writer: WriterInner::new(),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn app(&self) -> AppStore {
        AppStore {
            dir: self.root.join("app"),
            writer: Arc::clone(&self.writer),
        }
    }

    pub fn store(&self, project: &Path) -> DiskStore {
        DiskStore {
            dir: self.root.join("projects").join(project_segment(project)),
            writer: Arc::clone(&self.writer),
        }
    }

    pub fn flush(&self) {
        self.writer.flush();
    }
}

/// Per-project session store backed by one atomic file per slot under
/// `<store>/projects/<project-segment>/`.
#[derive(Clone)]
pub struct DiskStore {
    dir: PathBuf,
    writer: Arc<WriterInner>,
}

impl DiskStore {
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn path(&self, doc: DocId, slot: Slot) -> PathBuf {
        self.dir.join(format!("{doc}.{}", slot.extension()))
    }

    fn used_path(&self, doc: DocId) -> PathBuf {
        self.dir.join(format!("{doc}.used"))
    }

    pub fn read_checked(&self, doc: DocId, slot: Slot) -> Result<Option<String>, String> {
        let path = self.path(doc, slot);
        let Some(bytes) = self.writer.read_bytes(&path) else {
            return Ok(None);
        };
        String::from_utf8(bytes)
            .map(Some)
            .map_err(|e| e.to_string())
    }

    pub fn write_checked(&self, doc: DocId, slot: Slot, text: &str) -> Result<(), String> {
        let seq = self
            .writer
            .enqueue(self.path(doc, slot), Op::Write(text.as_bytes().to_vec()));
        self.writer.wait_for(seq)
    }

    pub fn remove_checked(&self, doc: DocId, slot: Slot) -> Result<(), String> {
        let seq = self.writer.enqueue(self.path(doc, slot), Op::Remove);
        self.writer.wait_for(seq)
    }

    pub fn flush(&self) {
        self.writer.flush();
    }
}

impl Store for DiskStore {
    fn read(&self, doc: DocId, slot: Slot) -> Option<String> {
        let bytes = self.writer.read_bytes(&self.path(doc, slot))?;
        String::from_utf8(bytes).ok()
    }

    fn write(&self, doc: DocId, slot: Slot, text: &str) {
        self.writer
            .enqueue(self.path(doc, slot), Op::Write(text.as_bytes().to_vec()));
    }

    fn remove(&self, doc: DocId, slot: Slot) {
        self.writer.enqueue(self.path(doc, slot), Op::Remove);
    }

    fn docs(&self, slot: Slot) -> Vec<DocId> {
        let ext = slot.extension();
        let mut found = BTreeSet::new();
        if let Ok(entries) = fs::read_dir(&self.dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_some_and(|e| e == ext)
                    && let Some(id) = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .and_then(|s| s.parse::<DocId>().ok())
                {
                    found.insert(id);
                }
            }
        }
        let (added, removed) = self.writer.pending_under(&self.dir);
        for path in added {
            if path.extension().is_some_and(|e| e == ext)
                && let Some(id) = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .and_then(|s| s.parse::<DocId>().ok())
            {
                found.insert(id);
            }
        }
        for path in removed {
            if path.extension().is_some_and(|e| e == ext)
                && let Some(id) = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .and_then(|s| s.parse::<DocId>().ok())
            {
                found.remove(&id);
            }
        }
        found.into_iter().collect()
    }

    fn used(&self, doc: DocId) -> Option<SystemTime> {
        if let Some(bytes) = self.writer.read_bytes(&self.used_path(doc))
            && let Ok(text) = std::str::from_utf8(&bytes)
            && let Ok(ms) = text.trim().parse::<u64>()
        {
            return Some(UNIX_EPOCH + std::time::Duration::from_millis(ms));
        }
        fs::metadata(self.path(doc, Slot::Document))
            .ok()?
            .modified()
            .ok()
    }

    fn set_used(&self, doc: DocId, at: SystemTime) {
        let ms = at
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        self.writer
            .enqueue(self.used_path(doc), Op::Write(ms.to_string().into_bytes()));
    }

    fn remove_used(&self, doc: DocId) {
        self.writer.enqueue(self.used_path(doc), Op::Remove);
    }
}

/// App-wide key-value store backed by atomic files under `<store>/app/`.
#[derive(Clone)]
pub struct AppStore {
    dir: PathBuf,
    writer: Arc<WriterInner>,
}

impl AppStore {
    pub fn open_dir(dir: impl Into<PathBuf>) -> Result<Self, String> {
        let dir = dir.into();
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        Ok(Self {
            dir,
            writer: WriterInner::new(),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn key_path(&self, key: &str) -> Result<PathBuf, String> {
        if key.is_empty() || key.starts_with('/') || key.ends_with('/') || key.contains('\0') {
            return Err(format!("invalid app store key: {key:?}"));
        }
        let mut path = self.dir.clone();
        for seg in key.split('/') {
            if seg.is_empty() || seg == "." || seg == ".." {
                return Err(format!("invalid app store key segment in {key:?}"));
            }
            path.push(encode_segment(seg));
        }
        Ok(path)
    }

    pub fn get(&self, key: &str) -> Option<String> {
        let bytes = self.get_bytes(key)?;
        String::from_utf8(bytes).ok()
    }

    pub fn get_bytes(&self, key: &str) -> Option<Vec<u8>> {
        let path = self.key_path(key).ok()?;
        self.writer.read_bytes(&path)
    }

    pub fn set(&self, key: &str, value: &str) {
        self.set_bytes(key, value.as_bytes());
    }

    pub fn set_checked(&self, key: &str, value: &str) -> Result<(), String> {
        self.set_bytes_checked(key, value.as_bytes())
    }

    pub fn set_bytes(&self, key: &str, value: &[u8]) {
        if let Ok(path) = self.key_path(key) {
            self.writer.enqueue(path, Op::Write(value.to_vec()));
        }
    }

    pub fn set_bytes_checked(&self, key: &str, value: &[u8]) -> Result<(), String> {
        let path = self.key_path(key)?;
        let seq = self.writer.enqueue(path, Op::Write(value.to_vec()));
        self.writer.wait_for(seq)
    }

    pub fn remove(&self, key: &str) {
        if let Ok(path) = self.key_path(key) {
            self.writer.enqueue(path, Op::Remove);
        }
    }

    pub fn remove_many(&self, keys: &[String]) -> Result<(), String> {
        let mut last = None;
        for key in keys {
            let path = self.key_path(key)?;
            last = Some(self.writer.enqueue(path, Op::Remove));
        }
        if let Some(seq) = last {
            self.writer.wait_for(seq)?;
        }
        Ok(())
    }

    pub fn keys_with_prefix(&self, prefix: &str) -> Result<Vec<String>, String> {
        let mut keys = BTreeSet::new();
        walk_keys(&self.dir, &self.dir, &mut keys)?;
        let (added, removed) = self.writer.pending_under(&self.dir);
        for path in added {
            if let Some(key) = path_to_key(&self.dir, &path) {
                keys.insert(key);
            }
        }
        for path in removed {
            if let Some(key) = path_to_key(&self.dir, &path) {
                keys.remove(&key);
            }
        }
        Ok(keys.into_iter().filter(|k| k.starts_with(prefix)).collect())
    }

    pub fn flush(&self) {
        self.writer.flush();
    }
}

fn encode_segment(seg: &str) -> String {
    let mut out = String::with_capacity(seg.len());
    for byte in seg.bytes() {
        let safe = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.');
        if safe {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

const HEX: &[u8; 16] = b"0123456789ABCDEF";

fn decode_segment(seg: &str) -> Option<String> {
    let bytes = seg.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn path_to_key(root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    let mut parts = Vec::new();
    for comp in rel.components() {
        let s = comp.as_os_str().to_str()?;
        parts.push(decode_segment(s)?);
    }
    let key = parts.join("/");
    // Ignore in-flight atomic temp files from write_durably.
    if key.ends_with(".part") || key.is_empty() {
        return None;
    }
    Some(key)
}

fn walk_keys(root: &Path, dir: &Path, out: &mut BTreeSet<String>) -> Result<(), String> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.to_string()),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            walk_keys(root, &path, out)?;
        } else if path.is_file()
            && let Some(key) = path_to_key(root, &path)
        {
            out.insert(key);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("shroom-disk-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn app_store_read_your_writes_and_persists_across_reopen() {
        let dir = temp_dir("app-rw");
        let local = LocalStore::open(&dir).unwrap();
        let app = local.app();
        app.set("settings", "{\"a\":1}");
        app.set("agent/proj#1/a1", "{\"done\":true}");
        app.set("model:dev.proj.1", "{\"model\":\"m\"}");
        app.set_bytes("ext/demo.wasm", b"\0asm");
        assert_eq!(app.get("settings").as_deref(), Some("{\"a\":1}"));
        assert_eq!(
            app.get("agent/proj#1/a1").as_deref(),
            Some("{\"done\":true}")
        );
        assert_eq!(
            app.get("model:dev.proj.1").as_deref(),
            Some("{\"model\":\"m\"}")
        );
        assert_eq!(
            app.get_bytes("ext/demo.wasm").as_deref(),
            Some(&b"\0asm"[..])
        );
        assert_eq!(
            app.keys_with_prefix("agent/proj#1/").unwrap(),
            vec!["agent/proj#1/a1".to_string()]
        );
        app.flush();
        drop(app);
        drop(local);

        let reopened = LocalStore::open(&dir).unwrap();
        let app = reopened.app();
        assert_eq!(app.get("settings").as_deref(), Some("{\"a\":1}"));
        assert_eq!(
            app.get("agent/proj#1/a1").as_deref(),
            Some("{\"done\":true}")
        );
        assert_eq!(
            app.get("model:dev.proj.1").as_deref(),
            Some("{\"model\":\"m\"}")
        );
        assert_eq!(
            app.get_bytes("ext/demo.wasm").as_deref(),
            Some(&b"\0asm"[..])
        );
        app.remove_many(&["settings".into(), "agent/proj#1/a1".into()])
            .unwrap();
        assert_eq!(app.get("settings"), None);
        assert!(app.keys_with_prefix("agent/").unwrap().is_empty());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn disk_store_coalesces_writes_and_tracks_docs_and_used() {
        let dir = temp_dir("proj");
        let local = LocalStore::open(&dir).unwrap();
        let store = local.store(Path::new("/home/fox/Project/shroom"));
        for i in 0..50 {
            store.write(1, Slot::Document, &format!("{{\"n\":{i}}}"));
        }
        assert_eq!(store.read(1, Slot::Document).as_deref(), Some("{\"n\":49}"));
        assert_eq!(store.docs(Slot::Document), vec![1]);
        let at = UNIX_EPOCH + std::time::Duration::from_millis(1_700_000_000_123);
        store.set_used(1, at);
        store.write_checked(2, Slot::Log, "{}\n").unwrap();
        store.flush();
        drop(store);
        drop(local);

        let reopened = LocalStore::open(&dir).unwrap();
        let store = reopened.store(Path::new("/home/fox/Project/shroom"));
        assert_eq!(store.read(1, Slot::Document).as_deref(), Some("{\"n\":49}"));
        assert_eq!(store.read(2, Slot::Log).as_deref(), Some("{}\n"));
        assert_eq!(store.used(1), Some(at));
        store.remove_checked(1, Slot::Document).unwrap();
        store.remove_used(1);
        assert_eq!(store.docs(Slot::Document), Vec::<DocId>::new());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn rejects_invalid_app_keys() {
        let dir = temp_dir("bad-keys");
        let local = LocalStore::open(&dir).unwrap();
        let app = local.app();
        assert!(app.set_checked("", "x").is_err());
        assert!(app.set_checked("../escape", "x").is_err());
        assert!(app.set_checked("/abs", "x").is_err());
        assert!(app.set_checked("a/./b", "x").is_err());
        assert!(app.set_checked("a//b", "x").is_err());
        assert!(app.set_checked("a\0b", "x").is_err());
        let _ = fs::remove_dir_all(dir);
    }
}
