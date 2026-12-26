//! Single background SQLite writer actor with typed, coalescing per-key pending maps.
//!
//! Storing each key family in its own typed map makes mismatched `(key, op)` pairs
//! unrepresentable at compile time and eliminates catch-all arms on apply.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use rusqlite::{Connection, Transaction, TransactionBehavior, params};
use shroom_core::DocId;

use super::legacy::migrate_legacy_disk;
use super::move_session::{doc_title, move_session_tx, prune_session_tx};
use super::now_ms;
use super::schema::{init_schema, open_write_conn};
use super::transcript_store;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SlotKey {
    pub project_id: String,
    pub doc_id: DocId,
    pub slot: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DocKey {
    pub project_id: String,
    pub doc_id: DocId,
}

#[derive(Clone)]
pub enum LogOp {
    Append { base_seq: i64, lines: Vec<Arc<str>> },
    Replace(Vec<Arc<str>>),
    Remove,
}

pub enum LogOverlay {
    /// No pending log operation for this session; read directly from SQLite.
    None,
    /// Exact replacement or removal currently queued; serve immediately.
    Exact(Option<String>),
    /// Incremental append queued at `seq`; wait for it to commit before reading.
    PendingAppend(u64),
}

#[derive(Clone)]
struct Entry<T> {
    seq: u64,
    op: T,
}

#[derive(Clone)]
enum WriteKey {
    App(String),
    Slot(SlotKey),
    Log(DocKey),
    Used(DocKey),
    Project(String),
}

enum WriteOp {
    App(String, Option<Arc<[u8]>>),
    Slot(SlotKey, Option<Arc<str>>),
    Log(DocKey, LogOp),
    Used(DocKey, Option<u64>),
    Project(String, String),
}

enum Cmd {
    Queued,
    MoveSession {
        from_id: String,
        to_id: String,
        to_path: String,
        doc: DocId,
        reply: Sender<Result<DocId, String>>,
    },
}

#[derive(Default)]
struct Shared {
    app: HashMap<String, Entry<Option<Arc<[u8]>>>>,
    slots: HashMap<SlotKey, Entry<Option<Arc<str>>>>,
    logs: HashMap<DocKey, Entry<LogOp>>,
    used: HashMap<DocKey, Entry<Option<u64>>>,
    projects: HashMap<String, Entry<String>>,
    queue: VecDeque<(WriteKey, u64)>,
    next_seq: u64,
    done_seq: u64,
    errors: HashMap<u64, String>,
    closed: bool,
}

impl Shared {
    fn next_seq(&mut self) -> u64 {
        self.next_seq += 1;
        self.next_seq
    }

    fn take_if_current(&mut self, key: &WriteKey, seq: u64) -> Option<WriteOp> {
        match key {
            WriteKey::App(k) => self
                .app
                .get(k)
                .filter(|e| e.seq == seq)
                .map(|e| WriteOp::App(k.clone(), e.op.clone())),
            WriteKey::Slot(k) => self
                .slots
                .get(k)
                .filter(|e| e.seq == seq)
                .map(|e| WriteOp::Slot(k.clone(), e.op.clone())),
            WriteKey::Log(k) => self
                .logs
                .get(k)
                .filter(|e| e.seq == seq)
                .map(|e| WriteOp::Log(k.clone(), e.op.clone())),
            WriteKey::Used(k) => self
                .used
                .get(k)
                .filter(|e| e.seq == seq)
                .map(|e| WriteOp::Used(k.clone(), e.op)),
            WriteKey::Project(id) => self
                .projects
                .get(id)
                .filter(|e| e.seq == seq)
                .map(|e| WriteOp::Project(id.clone(), e.op.clone())),
        }
    }

    fn remove_if_current(&mut self, key: &WriteKey, seq: u64) {
        match key {
            WriteKey::App(k) => {
                if self.app.get(k).is_some_and(|e| e.seq == seq) {
                    self.app.remove(k);
                }
            }
            WriteKey::Slot(k) => {
                if self.slots.get(k).is_some_and(|e| e.seq == seq) {
                    self.slots.remove(k);
                }
            }
            WriteKey::Log(k) => {
                if self.logs.get(k).is_some_and(|e| e.seq == seq) {
                    self.logs.remove(k);
                }
            }
            WriteKey::Used(k) => {
                if self.used.get(k).is_some_and(|e| e.seq == seq) {
                    self.used.remove(k);
                }
            }
            WriteKey::Project(id) => {
                if self.projects.get(id).is_some_and(|e| e.seq == seq) {
                    self.projects.remove(id);
                }
            }
        }
    }
}

pub struct WriterInner {
    shared: Mutex<Shared>,
    cv: Condvar,
    tx: Option<Sender<Cmd>>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl WriterInner {
    pub fn new(db_path: PathBuf) -> Result<Arc<Self>, String> {
        let mut conn = open_write_conn(&db_path)?;
        init_schema(&mut conn)?;
        if let Some(store_dir) = db_path.parent() {
            migrate_legacy_disk(&mut conn, store_dir)?;
        }
        let (tx, rx) = mpsc::channel();
        let inner = Arc::new(Self {
            shared: Mutex::new(Shared::default()),
            cv: Condvar::new(),
            tx: Some(tx),
            thread: Mutex::new(None),
        });
        let worker = Arc::clone(&inner);
        let handle = std::thread::Builder::new()
            .name("shroom-sqlite".into())
            .spawn(move || writer_loop(worker, conn, rx))
            .map_err(|e| format!("could not spawn sqlite writer thread: {e}"))?;
        if let Ok(mut slot) = inner.thread.lock() {
            *slot = Some(handle);
        }
        Ok(inner)
    }

    fn notify(&self) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(Cmd::Queued);
        }
    }

    pub fn enqueue_app(&self, key: String, value: Option<Arc<[u8]>>) -> u64 {
        let seq = {
            let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            let seq = st.next_seq();
            st.app.insert(key.clone(), Entry { seq, op: value });
            st.queue.push_back((WriteKey::App(key), seq));
            seq
        };
        self.notify();
        seq
    }

    pub fn enqueue_slot(&self, key: SlotKey, value: Option<Arc<str>>) -> u64 {
        let seq = {
            let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            let seq = st.next_seq();
            st.slots.insert(key.clone(), Entry { seq, op: value });
            st.queue.push_back((WriteKey::Slot(key), seq));
            seq
        };
        self.notify();
        seq
    }

    pub fn enqueue_log_replace(&self, key: DocKey, lines: Vec<Arc<str>>) -> u64 {
        let op = if lines.is_empty() {
            LogOp::Remove
        } else {
            LogOp::Replace(lines)
        };
        let seq = {
            let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            let seq = st.next_seq();
            st.logs.insert(key.clone(), Entry { seq, op });
            st.queue.push_back((WriteKey::Log(key), seq));
            seq
        };
        self.notify();
        seq
    }

    pub fn enqueue_log_remove(&self, key: DocKey) -> u64 {
        let seq = {
            let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            let seq = st.next_seq();
            st.logs.insert(
                key.clone(),
                Entry {
                    seq,
                    op: LogOp::Remove,
                },
            );
            st.queue.push_back((WriteKey::Log(key), seq));
            seq
        };
        self.notify();
        seq
    }

    /// Queue an incremental append, coalescing into a contiguous pending
    /// `Replace` or `Append` when present. Returns `None` if an incompatible
    /// pending log op is in flight (caller should fall back to replace).
    pub fn enqueue_log_append(
        &self,
        key: DocKey,
        base_seq: i64,
        lines: Vec<Arc<str>>,
    ) -> Option<u64> {
        let seq = {
            let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            let next_seq = st.next_seq + 1;
            match st.logs.get_mut(&key) {
                None => {
                    st.logs.insert(
                        key.clone(),
                        Entry {
                            seq: next_seq,
                            op: LogOp::Append { base_seq, lines },
                        },
                    );
                }
                Some(entry) => match &mut entry.op {
                    LogOp::Replace(existing) if existing.len() as i64 == base_seq => {
                        existing.extend(lines);
                        entry.seq = next_seq;
                    }
                    LogOp::Append {
                        base_seq: existing_base,
                        lines: existing,
                    } if *existing_base + existing.len() as i64 == base_seq => {
                        existing.extend(lines);
                        entry.seq = next_seq;
                    }
                    LogOp::Remove if base_seq == 0 => {
                        entry.seq = next_seq;
                        entry.op = LogOp::Replace(lines);
                    }
                    _ => return None,
                },
            }
            st.next_seq = next_seq;
            st.queue.push_back((WriteKey::Log(key), next_seq));
            next_seq
        };
        self.notify();
        Some(seq)
    }

    pub fn enqueue_used(&self, key: DocKey, ms: Option<u64>) -> u64 {
        let seq = {
            let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            let seq = st.next_seq();
            st.used.insert(key.clone(), Entry { seq, op: ms });
            st.queue.push_back((WriteKey::Used(key), seq));
            seq
        };
        self.notify();
        seq
    }

    pub fn enqueue_project(&self, id: String, path: String) -> u64 {
        let seq = {
            let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            let seq = st.next_seq();
            st.projects.insert(id.clone(), Entry { seq, op: path });
            st.queue.push_back((WriteKey::Project(id), seq));
            seq
        };
        self.notify();
        seq
    }

    pub fn wait_for(&self, target: u64) -> Result<(), String> {
        let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        while st.done_seq < target && !st.closed {
            st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        if let Some(err) = st.errors.remove(&target) {
            return Err(err);
        }
        Ok(())
    }

    pub fn flush(&self) {
        let target = {
            let st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            st.next_seq
        };
        if target > 0 {
            let _ = self.wait_for(target);
        }
    }

    pub fn pending_app(&self, key: &str) -> Option<Option<Arc<[u8]>>> {
        let st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        st.app.get(key).map(|e| e.op.clone())
    }

    pub fn pending_slot(&self, key: &SlotKey) -> Option<Option<Arc<str>>> {
        let st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        st.slots.get(key).map(|e| e.op.clone())
    }

    pub fn pending_log_overlay(&self, key: &DocKey) -> LogOverlay {
        let st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        match st.logs.get(key) {
            None => LogOverlay::None,
            Some(entry) => match &entry.op {
                LogOp::Remove => LogOverlay::Exact(None),
                LogOp::Replace(lines) => {
                    if lines.is_empty() {
                        LogOverlay::Exact(None)
                    } else {
                        let mut out = String::new();
                        for line in lines {
                            out.push_str(line);
                            out.push('\n');
                        }
                        LogOverlay::Exact(Some(out))
                    }
                }
                LogOp::Append { .. } => LogOverlay::PendingAppend(entry.seq),
            },
        }
    }

    pub fn pending_used(&self, key: &DocKey) -> Option<Option<u64>> {
        let st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        st.used.get(key).map(|e| e.op)
    }

    pub fn pending_app_keys(&self) -> (Vec<String>, Vec<String>) {
        let st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let mut added = Vec::new();
        let mut removed = Vec::new();
        for (k, entry) in &st.app {
            match entry.op {
                Some(_) => added.push(k.clone()),
                None => removed.push(k.clone()),
            }
        }
        (added, removed)
    }

    pub fn pending_slot_docs(
        &self,
        project_id: &str,
        slot: &'static str,
    ) -> (Vec<DocId>, Vec<DocId>) {
        let st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let mut added = Vec::new();
        let mut removed = Vec::new();
        for (k, entry) in &st.slots {
            if k.project_id == project_id && k.slot == slot {
                match entry.op {
                    Some(_) => added.push(k.doc_id),
                    None => removed.push(k.doc_id),
                }
            }
        }
        (added, removed)
    }

    pub fn pending_log_docs(&self, project_id: &str) -> (Vec<DocId>, Vec<DocId>) {
        let st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let mut added = Vec::new();
        let mut removed = Vec::new();
        for (k, entry) in &st.logs {
            if k.project_id != project_id {
                continue;
            }
            match &entry.op {
                LogOp::Remove => removed.push(k.doc_id),
                LogOp::Replace(lines) if lines.is_empty() => removed.push(k.doc_id),
                LogOp::Replace(_) => added.push(k.doc_id),
                LogOp::Append { lines, .. } if !lines.is_empty() => added.push(k.doc_id),
                LogOp::Append { .. } => {}
            }
        }
        (added, removed)
    }

    pub fn move_session(
        &self,
        from_id: String,
        to_id: String,
        to_path: String,
        doc: DocId,
    ) -> Result<DocId, String> {
        self.flush();
        let (reply_tx, reply_rx) = mpsc::channel();
        let Some(tx) = &self.tx else {
            return Err("sqlite writer is closed".into());
        };
        tx.send(Cmd::MoveSession {
            from_id,
            to_id,
            to_path,
            doc,
            reply: reply_tx,
        })
        .map_err(|_| "sqlite writer is closed".to_string())?;
        reply_rx
            .recv()
            .map_err(|_| "sqlite writer stopped before replying".to_string())?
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

fn pop_next(inner: &WriterInner) -> Option<(WriteKey, u64, Option<WriteOp>)> {
    let mut st = inner.shared.lock().unwrap_or_else(|e| e.into_inner());
    st.queue.pop_front().map(|(key, seq)| {
        let op = st.take_if_current(&key, seq);
        (key, seq, op)
    })
}

fn finish_seq(inner: &WriterInner, key: &WriteKey, seq: u64, res: Result<(), String>) {
    let mut st = inner.shared.lock().unwrap_or_else(|e| e.into_inner());
    if let Err(err) = res {
        if st.errors.len() > 256 {
            st.errors.clear();
        }
        st.errors.insert(seq, err);
    }
    st.remove_if_current(key, seq);
    if seq > st.done_seq {
        st.done_seq = seq;
    }
    inner.cv.notify_all();
}

fn run_single_tx(conn: &mut Connection, op: &WriteOp, ts: i64) -> Result<(), String> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    apply_op_tx(&tx, op, ts)?;
    tx.commit().map_err(|e| e.to_string())
}

fn drain_and_apply(inner: &WriterInner, conn: &mut Connection) -> bool {
    let mut batch = Vec::new();
    while let Some(item) = pop_next(inner) {
        batch.push(item);
    }
    if batch.is_empty() {
        return false;
    }
    let ts = now_ms();
    let batch_res = (|| -> Result<(), String> {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        for (_, _, op) in &batch {
            if let Some(op) = op {
                apply_op_tx(&tx, op, ts)?;
            }
        }
        tx.commit().map_err(|e| e.to_string())
    })();
    if batch_res.is_ok() {
        for (key, seq, _) in batch {
            finish_seq(inner, &key, seq, Ok(()));
        }
    } else {
        // Replay individually so valid ops still land with exact per-op errors.
        for (key, seq, op) in batch {
            let res = match op {
                None => Ok(()),
                Some(op) => run_single_tx(conn, &op, ts),
            };
            finish_seq(inner, &key, seq, res);
        }
    }
    true
}

fn writer_loop(inner: Arc<WriterInner>, mut conn: Connection, rx: Receiver<Cmd>) {
    loop {
        if drain_and_apply(&inner, &mut conn) {
            continue;
        }
        match rx.recv() {
            Ok(Cmd::Queued) => {}
            Ok(Cmd::MoveSession {
                from_id,
                to_id,
                to_path,
                doc,
                reply,
            }) => {
                drain_and_apply(&inner, &mut conn);
                let res = move_session_tx(&mut conn, &from_id, &to_id, &to_path, doc);
                let _ = reply.send(res);
            }
            Err(_) => {
                drain_and_apply(&inner, &mut conn);
                let mut st = inner.shared.lock().unwrap_or_else(|e| e.into_inner());
                st.closed = true;
                inner.cv.notify_all();
                return;
            }
        }
    }
}

fn apply_op_tx(tx: &Transaction<'_>, op: &WriteOp, ts: i64) -> Result<(), String> {
    match op {
        WriteOp::App(key, Some(bytes)) => {
            tx.execute(
                "INSERT INTO app_kv (key, value, updated_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                params![key, &**bytes, ts],
            )
            .map_err(|e| e.to_string())?;
        }
        WriteOp::App(key, None) => {
            tx.execute("DELETE FROM app_kv WHERE key = ?1", params![key])
                .map_err(|e| e.to_string())?;
        }
        WriteOp::Slot(k, Some(text)) => {
            write_slot_tx(tx, &k.project_id, k.doc_id as i64, k.slot, text, ts)?;
        }
        WriteOp::Slot(k, None) => {
            remove_slot_tx(tx, &k.project_id, k.doc_id as i64, k.slot)?;
        }
        WriteOp::Log(k, LogOp::Append { base_seq, lines }) => {
            let refs: Vec<&str> = lines.iter().map(|s| s.as_ref()).collect();
            let appended = transcript_store::append_log_tx(
                tx,
                &k.project_id,
                k.doc_id as i64,
                *base_seq,
                &refs,
            )?;
            if !appended {
                return Err(format!(
                    "log sequence mismatch for session {} (expected base_seq={base_seq})",
                    k.doc_id
                ));
            }
        }
        WriteOp::Log(k, LogOp::Replace(lines)) => {
            let refs: Vec<&str> = lines.iter().map(|s| s.as_ref()).collect();
            transcript_store::write_log_lines_tx(tx, &k.project_id, k.doc_id as i64, &refs)?;
        }
        WriteOp::Log(k, LogOp::Remove) => {
            transcript_store::delete_messages_tx(tx, &k.project_id, k.doc_id as i64)?;
            prune_session_tx(tx, &k.project_id, k.doc_id as i64)?;
        }
        WriteOp::Used(k, Some(ms)) => {
            let doc_i = k.doc_id as i64;
            tx.execute(
                "INSERT INTO sessions (project_id, doc_id, title, used_ms, updated_at)
                 VALUES (?1, ?2, '', ?3, ?4)
                 ON CONFLICT(project_id, doc_id) DO UPDATE SET
                   used_ms = excluded.used_ms,
                   updated_at = excluded.updated_at",
                params![&k.project_id, doc_i, *ms as i64, ts],
            )
            .map_err(|e| e.to_string())?;
        }
        WriteOp::Used(k, None) => {
            let doc_i = k.doc_id as i64;
            tx.execute(
                "UPDATE sessions SET used_ms = NULL, updated_at = ?3
                 WHERE project_id = ?1 AND doc_id = ?2",
                params![&k.project_id, doc_i, ts],
            )
            .map_err(|e| e.to_string())?;
            prune_session_tx(tx, &k.project_id, doc_i)?;
        }
        WriteOp::Project(id, path) => {
            tx.execute(
                "INSERT INTO projects (id, path) VALUES (?1, ?2)
                 ON CONFLICT(id) DO UPDATE SET path = excluded.path",
                params![id, path],
            )
            .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

pub fn write_slot_tx(
    tx: &Transaction<'_>,
    project_id: &str,
    doc_i: i64,
    slot: &str,
    text: &str,
    ts: i64,
) -> Result<(), String> {
    tx.execute(
        "INSERT INTO slots (project_id, doc_id, slot, value, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(project_id, doc_id, slot) DO UPDATE SET
           value = excluded.value,
           updated_at = excluded.updated_at",
        params![project_id, doc_i, slot, text, ts],
    )
    .map_err(|e| e.to_string())?;

    if slot == "doc" {
        let title = doc_title(text);
        tx.execute(
            "INSERT INTO sessions (project_id, doc_id, title, used_ms, updated_at)
             VALUES (?1, ?2, ?3, NULL, ?4)
             ON CONFLICT(project_id, doc_id) DO UPDATE SET
               title = excluded.title,
               updated_at = excluded.updated_at",
            params![project_id, doc_i, title, ts],
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn remove_slot_tx(
    tx: &Transaction<'_>,
    project_id: &str,
    doc_i: i64,
    slot: &str,
) -> Result<(), String> {
    tx.execute(
        "DELETE FROM slots WHERE project_id = ?1 AND doc_id = ?2 AND slot = ?3",
        params![project_id, doc_i, slot],
    )
    .map_err(|e| e.to_string())?;
    if slot == "doc" {
        prune_session_tx(tx, project_id, doc_i)?;
    }
    Ok(())
}
