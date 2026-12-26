//! Durable, multi-process-safe SQLite storage for shroom.
//!
//! One database file at `<data_dir>/store/shroom.db` (WAL mode, `NORMAL` sync,
//! `busy_timeout = 5000`), with:
//! - `app_kv`: app-wide key-value pairs (`settings`, `keys`, `limits`,
//!   `ext/<id>.wasm`, `ext-state/<id>`, `agent/<scope>/<id>`, ...).
//! - `projects`: project ids (`project_segment(path)`) and their paths.
//! - `sessions`: one indexed row per session (`title`, `used_ms`, `updated_at`).
//! - `slots`: raw session slots (`doc`, `log`, `live`, `model`, `shared`).
//! - `messages` + `messages_fts`: normalized, FTS5-indexed transcript records
//!   kept in sync automatically whenever a session's `log` slot is written.
//!
//! Writes go through a single background writer thread with per-key coalescing
//! and an in-memory read-your-writes overlay, so callers never block on disk
//! I/O. `*_checked` operations and `flush` wait until the writer commits.
//! Dropping the last handle drains and joins the writer thread.
//!
//! `query_readonly` (exposed to models via `sessions.sql` / `sessions.schema`)
//! runs against a read-only connection with a SQLite authorizer that denies
//! writes, pragmas, `ATTACH`, and access to `app_kv` / `meta` (so API keys and
//! OAuth tokens can never leak), plus a 5-second progress-handler timeout.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::types::{Value as SqlValue, ValueRef};
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};
use serde::Serialize;
use serde_json::{Value, json};
use shroom_core::DocId;

use crate::store::{Slot, Store};
use crate::transcript::{Block, Record, Stop};

const DB_FILE: &str = "shroom.db";
const MIGRATION_FLAG: &str = "migrated_disk_v1";
const DEFAULT_SQL_LIMIT: usize = 200;
const MAX_SQL_LIMIT: usize = 1_000;
const SQL_TIMEOUT: Duration = Duration::from_secs(5);
const PREVIEW_CHARS: usize = 120;

/// Schema summary and query guide returned by `sessions.schema()` and injected
/// into the model's system prompt.
pub const SQL_DOCS: &str = r#"Session SQL (read-only SQLite + FTS5 over your sessions; secrets/app_kv are blocked):
sessions.sql(query, paramsOrOpts?) -> { columns, rows, row_count, truncated }
  paramsOrOpts: array of bound params, or { params?: [...], limit?: 1..1000 } (default limit 200)
sessions.schema() -> string  full schema and example queries

Tables:
  projects(id, path)
  sessions(project_id, doc_id, title, used_ms, updated_at)
  messages(project_id, doc_id, seq, role, kind, model, stop_reason, text,
           input_tokens, output_tokens, cache_read, cache_write, tool_names, raw_json)
  messages_fts(text, project_id, doc_id, seq, role)  -- FTS5 MATCH virtual table
  slots(project_id, doc_id, slot, value, updated_at)  -- slot in ('doc','log','live','model','shared')

Examples:
  await sessions.sql("SELECT doc_id, title, used_ms FROM sessions WHERE project_id = ? ORDER BY used_ms DESC LIMIT 20", [projectId])
  await sessions.sql("SELECT m.doc_id, m.seq, m.role, substr(m.text,1,200) FROM messages_fts f JOIN messages m USING (project_id, doc_id, seq) WHERE messages_fts MATCH ? ORDER BY bm25(messages_fts) LIMIT 20", ["migration"])
  await sessions.sql("SELECT model, COUNT(*) turns, SUM(input_tokens) inp, SUM(output_tokens) out FROM messages WHERE role='assistant' GROUP BY model")"#;

/// System-prompt docs scoped to the active session.
pub fn sql_docs(project_id: &str, doc_id: DocId) -> String {
    format!("{SQL_DOCS}\nCurrent session: project_id = {project_id:?}, doc_id = {doc_id}")
}

/// The result of a read-only SQL query.
#[derive(Clone, Debug, Serialize)]
pub struct SqlResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    pub row_count: usize,
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum PendingKey {
    App(String),
    Slot(String, DocId, &'static str),
    Used(String, DocId),
}

#[derive(Clone)]
enum Op {
    WriteBytes(Vec<u8>),
    WriteText(String),
    WriteUsed(Option<u64>),
    Remove,
}

struct PendingEntry {
    seq: u64,
    op: Op,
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

struct Shared {
    pending: HashMap<PendingKey, PendingEntry>,
    queue: VecDeque<(PendingKey, u64)>,
    next_seq: u64,
    done_seq: u64,
    errors: HashMap<u64, String>,
    closed: bool,
}

struct WriterInner {
    shared: Mutex<Shared>,
    cv: Condvar,
    tx: Option<Sender<Cmd>>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl WriterInner {
    fn new(db_path: PathBuf) -> Result<Arc<Self>, String> {
        let mut conn = open_write_conn(&db_path)?;
        init_schema(&conn)?;
        migrate_legacy_disk(
            &mut conn,
            db_path.parent().unwrap_or_else(|| Path::new(".")),
        )?;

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
            .name("shroom-sqlite".into())
            .spawn(move || writer_loop(worker, conn, rx))
            .map_err(|e| format!("could not spawn sqlite writer thread: {e}"))?;
        if let Ok(mut slot) = inner.thread.lock() {
            *slot = Some(handle);
        }
        Ok(inner)
    }

    fn enqueue(&self, key: PendingKey, op: Op) -> u64 {
        let seq = {
            let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            st.next_seq += 1;
            let seq = st.next_seq;
            st.pending.insert(key.clone(), PendingEntry { seq, op });
            st.queue.push_back((key, seq));
            seq
        };
        if let Some(tx) = &self.tx {
            let _ = tx.send(Cmd::Queued);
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

    fn pending_op(&self, key: &PendingKey) -> Option<Op> {
        let st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        st.pending.get(key).map(|entry| entry.op.clone())
    }

    fn pending_app_keys(&self) -> (Vec<String>, Vec<String>) {
        let st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let mut added = Vec::new();
        let mut removed = Vec::new();
        for (key, entry) in &st.pending {
            if let PendingKey::App(k) = key {
                match entry.op {
                    Op::WriteBytes(_) | Op::WriteText(_) => added.push(k.clone()),
                    Op::Remove => removed.push(k.clone()),
                    Op::WriteUsed(_) => {}
                }
            }
        }
        (added, removed)
    }

    fn pending_docs(&self, project_id: &str, slot: &'static str) -> (Vec<DocId>, Vec<DocId>) {
        let st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let mut added = Vec::new();
        let mut removed = Vec::new();
        for (key, entry) in &st.pending {
            if let PendingKey::Slot(p, doc, s) = key
                && p == project_id
                && *s == slot
            {
                match entry.op {
                    Op::WriteText(_) | Op::WriteBytes(_) => added.push(*doc),
                    Op::Remove => removed.push(*doc),
                    Op::WriteUsed(_) => {}
                }
            }
        }
        (added, removed)
    }

    fn move_session(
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

fn writer_loop(inner: Arc<WriterInner>, mut conn: Connection, rx: Receiver<Cmd>) {
    loop {
        if let Some((key, seq, op)) = pop_next(&inner) {
            let res = match op {
                None => Ok(()),
                Some(op) => apply_op(&mut conn, &key, op),
            };
            finish_seq(&inner, &key, seq, res);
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
                // Drain any ops queued just before MoveSession so the move sees them.
                while let Some((key, seq, op)) = pop_next(&inner) {
                    let res = match op {
                        None => Ok(()),
                        Some(op) => apply_op(&mut conn, &key, op),
                    };
                    finish_seq(&inner, &key, seq, res);
                }
                let res = move_session_tx(&mut conn, &from_id, &to_id, &to_path, doc);
                let _ = reply.send(res);
            }
            Err(_) => {
                // Drain anything pushed right before drop, then exit.
                while let Some((key, seq, op)) = pop_next(&inner) {
                    let res = match op {
                        None => Ok(()),
                        Some(op) => apply_op(&mut conn, &key, op),
                    };
                    finish_seq(&inner, &key, seq, res);
                }
                let mut st = inner.shared.lock().unwrap_or_else(|e| e.into_inner());
                st.closed = true;
                inner.cv.notify_all();
                return;
            }
        }
    }
}

fn pop_next(inner: &WriterInner) -> Option<(PendingKey, u64, Option<Op>)> {
    let mut st = inner.shared.lock().unwrap_or_else(|e| e.into_inner());
    st.queue.pop_front().map(|(key, seq)| {
        let op = st.pending.get(&key).and_then(|entry| {
            // Only apply the newest op queued for this key; older seqs coalesce.
            if entry.seq == seq {
                Some(entry.op.clone())
            } else {
                None
            }
        });
        (key, seq, op)
    })
}

fn finish_seq(inner: &WriterInner, key: &PendingKey, seq: u64, res: Result<(), String>) {
    let mut st = inner.shared.lock().unwrap_or_else(|e| e.into_inner());
    if let Err(err) = res {
        if st.errors.len() > 256 {
            st.errors.clear();
        }
        st.errors.insert(seq, err);
    }
    if st.pending.get(key).is_some_and(|e| e.seq == seq) {
        st.pending.remove(key);
    }
    if seq > st.done_seq {
        st.done_seq = seq;
    }
    inner.cv.notify_all();
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn open_write_conn(path: &Path) -> Result<Connection, String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let conn = Connection::open(path).map_err(|e| e.to_string())?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA busy_timeout = 5000;
         PRAGMA foreign_keys = ON;",
    )
    .map_err(|e| e.to_string())?;
    Ok(conn)
}

fn open_read_conn(path: &Path) -> Result<Connection, String> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags).map_err(|e| e.to_string())?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| e.to_string())?;
    Ok(conn)
}

fn init_schema(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS app_kv (
            key        TEXT PRIMARY KEY,
            value      BLOB NOT NULL,
            updated_at INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS projects (
            id   TEXT PRIMARY KEY,
            path TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS sessions (
            project_id TEXT NOT NULL,
            doc_id     INTEGER NOT NULL,
            title      TEXT NOT NULL DEFAULT '',
            used_ms    INTEGER,
            updated_at INTEGER NOT NULL,
            PRIMARY KEY (project_id, doc_id)
        );
        CREATE INDEX IF NOT EXISTS idx_sessions_used
            ON sessions(project_id, used_ms DESC);

        CREATE TABLE IF NOT EXISTS slots (
            project_id TEXT NOT NULL,
            doc_id     INTEGER NOT NULL,
            slot       TEXT NOT NULL,
            value      TEXT NOT NULL,
            updated_at INTEGER NOT NULL,
            PRIMARY KEY (project_id, doc_id, slot)
        );

        CREATE TABLE IF NOT EXISTS messages (
            project_id    TEXT NOT NULL,
            doc_id        INTEGER NOT NULL,
            seq           INTEGER NOT NULL,
            role          TEXT NOT NULL,
            kind          TEXT NOT NULL,
            model         TEXT,
            stop_reason   TEXT,
            text          TEXT NOT NULL,
            input_tokens  INTEGER,
            output_tokens INTEGER,
            cache_read    INTEGER,
            cache_write   INTEGER,
            tool_names    TEXT,
            raw_json      TEXT NOT NULL,
            PRIMARY KEY (project_id, doc_id, seq)
        );
        CREATE INDEX IF NOT EXISTS idx_messages_role
            ON messages(project_id, doc_id, role);
        CREATE INDEX IF NOT EXISTS idx_messages_model
            ON messages(model);

        CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
            text,
            project_id UNINDEXED,
            doc_id UNINDEXED,
            seq UNINDEXED,
            role UNINDEXED,
            tokenize = 'porter unicode61'
        );

        CREATE TABLE IF NOT EXISTS meta (
            key   TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );",
    )
    .map_err(|e| e.to_string())
}

fn apply_op(conn: &mut Connection, key: &PendingKey, op: Op) -> Result<(), String> {
    let ts = now_ms();
    match (key, op) {
        (PendingKey::App(k), Op::WriteBytes(bytes)) => {
            conn.execute(
                "INSERT INTO app_kv (key, value, updated_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                params![k, bytes, ts],
            )
            .map_err(|e| e.to_string())?;
        }
        (PendingKey::App(k), Op::WriteText(text)) => {
            conn.execute(
                "INSERT INTO app_kv (key, value, updated_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                params![k, text.as_bytes(), ts],
            )
            .map_err(|e| e.to_string())?;
        }
        (PendingKey::App(k), Op::Remove) => {
            conn.execute("DELETE FROM app_kv WHERE key = ?1", params![k])
                .map_err(|e| e.to_string())?;
        }
        (PendingKey::Slot(project_id, doc_id, slot), Op::WriteText(text)) => {
            let doc_i = *doc_id as i64;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|e| e.to_string())?;
            write_slot_tx(&tx, project_id, doc_i, slot, &text, ts)?;
            tx.commit().map_err(|e| e.to_string())?;
        }
        (PendingKey::Slot(project_id, doc_id, slot), Op::Remove) => {
            let doc_i = *doc_id as i64;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|e| e.to_string())?;
            remove_slot_tx(&tx, project_id, doc_i, slot)?;
            tx.commit().map_err(|e| e.to_string())?;
        }
        (PendingKey::Used(project_id, doc_id), Op::WriteUsed(Some(ms))) => {
            let doc_i = *doc_id as i64;
            conn.execute(
                "INSERT INTO sessions (project_id, doc_id, title, used_ms, updated_at)
                 VALUES (?1, ?2, '', ?3, ?4)
                 ON CONFLICT(project_id, doc_id) DO UPDATE SET
                   used_ms = excluded.used_ms,
                   updated_at = excluded.updated_at",
                params![project_id, doc_i, ms as i64, ts],
            )
            .map_err(|e| e.to_string())?;
        }
        (PendingKey::Used(project_id, doc_id), Op::WriteUsed(None) | Op::Remove) => {
            let doc_i = *doc_id as i64;
            conn.execute(
                "UPDATE sessions SET used_ms = NULL, updated_at = ?3
                 WHERE project_id = ?1 AND doc_id = ?2",
                params![project_id, doc_i, ts],
            )
            .map_err(|e| e.to_string())?;
            conn.execute(
                "DELETE FROM sessions
                 WHERE project_id = ?1 AND doc_id = ?2
                   AND NOT EXISTS (SELECT 1 FROM slots WHERE project_id = ?1 AND doc_id = ?2)",
                params![project_id, doc_i],
            )
            .map_err(|e| e.to_string())?;
        }
        _ => {}
    }
    Ok(())
}

fn write_slot_tx(
    tx: &rusqlite::Transaction<'_>,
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
    } else if slot == "log" {
        reindex_log_tx(tx, project_id, doc_i, text)?;
    }
    Ok(())
}

fn remove_slot_tx(
    tx: &rusqlite::Transaction<'_>,
    project_id: &str,
    doc_i: i64,
    slot: &str,
) -> Result<(), String> {
    tx.execute(
        "DELETE FROM slots WHERE project_id = ?1 AND doc_id = ?2 AND slot = ?3",
        params![project_id, doc_i, slot],
    )
    .map_err(|e| e.to_string())?;

    if slot == "log" {
        delete_messages_tx(tx, project_id, doc_i)?;
    }
    if slot == "doc" {
        tx.execute(
            "DELETE FROM sessions
             WHERE project_id = ?1 AND doc_id = ?2
               AND used_ms IS NULL
               AND NOT EXISTS (SELECT 1 FROM slots WHERE project_id = ?1 AND doc_id = ?2)",
            params![project_id, doc_i],
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn move_session_tx(
    conn: &mut Connection,
    from_id: &str,
    to_id: &str,
    to_path: &str,
    doc: DocId,
) -> Result<DocId, String> {
    let ts = now_ms();
    let from_i = doc as i64;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;

    tx.execute(
        "INSERT INTO projects (id, path) VALUES (?1, ?2)
         ON CONFLICT(id) DO UPDATE SET path = excluded.path",
        params![to_id, to_path],
    )
    .map_err(|e| e.to_string())?;

    let target_id = if from_id == to_id {
        doc
    } else {
        let mut next = doc;
        loop {
            let exists: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM slots WHERE project_id = ?1 AND doc_id = ?2)",
                    params![to_id, next as i64],
                    |r| r.get(0),
                )
                .map_err(|e| e.to_string())?;
            if !exists {
                break next;
            }
            next += 1;
        }
    };
    let to_i = target_id as i64;

    if from_id == to_id && to_i == from_i {
        tx.commit().map_err(|e| e.to_string())?;
        return Ok(doc);
    }

    // Copy slots, updating the JSON id field inside the 'doc' slot.
    let mut rows: Vec<(String, String)> = Vec::new();
    {
        let mut stmt = tx
            .prepare("SELECT slot, value FROM slots WHERE project_id = ?1 AND doc_id = ?2")
            .map_err(|e| e.to_string())?;
        let iter = stmt
            .query_map(params![from_id, from_i], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(|e| e.to_string())?;
        for row in iter {
            rows.push(row.map_err(|e| e.to_string())?);
        }
    }

    let mut title = String::new();
    for (slot, value) in rows {
        let next_value = if slot == "doc" {
            let updated = rewrite_doc_id(&value, target_id);
            title = doc_title(&updated);
            updated
        } else {
            value
        };
        tx.execute(
            "INSERT INTO slots (project_id, doc_id, slot, value, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(project_id, doc_id, slot) DO UPDATE SET
               value = excluded.value, updated_at = excluded.updated_at",
            params![to_id, to_i, slot, next_value, ts],
        )
        .map_err(|e| e.to_string())?;
    }

    // Move session metadata row (preserving used_ms).
    let used_ms: Option<i64> = tx
        .query_row(
            "SELECT used_ms FROM sessions WHERE project_id = ?1 AND doc_id = ?2",
            params![from_id, from_i],
            |r| r.get(0),
        )
        .ok()
        .flatten();
    if title.is_empty() {
        title = tx
            .query_row(
                "SELECT title FROM sessions WHERE project_id = ?1 AND doc_id = ?2",
                params![from_id, from_i],
                |r| r.get(0),
            )
            .unwrap_or_default();
    }
    tx.execute(
        "INSERT INTO sessions (project_id, doc_id, title, used_ms, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(project_id, doc_id) DO UPDATE SET
           title = excluded.title,
           used_ms = COALESCE(excluded.used_ms, sessions.used_ms),
           updated_at = excluded.updated_at",
        params![to_id, to_i, title, used_ms, ts],
    )
    .map_err(|e| e.to_string())?;

    // Move indexed messages + FTS5 entries directly (no re-parsing needed).
    tx.execute(
        "DELETE FROM messages_fts WHERE project_id = ?1 AND doc_id = ?2",
        params![to_id, to_i],
    )
    .map_err(|e| e.to_string())?;
    tx.execute(
        "DELETE FROM messages WHERE project_id = ?1 AND doc_id = ?2",
        params![to_id, to_i],
    )
    .map_err(|e| e.to_string())?;
    tx.execute(
        "UPDATE messages SET project_id = ?1, doc_id = ?2
         WHERE project_id = ?3 AND doc_id = ?4",
        params![to_id, to_i, from_id, from_i],
    )
    .map_err(|e| e.to_string())?;
    tx.execute(
        "UPDATE messages_fts SET project_id = ?1, doc_id = ?2
         WHERE project_id = ?3 AND doc_id = ?4",
        params![to_id, to_i, from_id, from_i],
    )
    .map_err(|e| e.to_string())?;

    // Remove source rows.
    tx.execute(
        "DELETE FROM slots WHERE project_id = ?1 AND doc_id = ?2",
        params![from_id, from_i],
    )
    .map_err(|e| e.to_string())?;
    tx.execute(
        "DELETE FROM sessions WHERE project_id = ?1 AND doc_id = ?2",
        params![from_id, from_i],
    )
    .map_err(|e| e.to_string())?;

    tx.commit().map_err(|e| e.to_string())?;
    Ok(target_id)
}

fn rewrite_doc_id(text: &str, id: DocId) -> String {
    match serde_json::from_str::<Value>(text) {
        Ok(mut value) => {
            value["id"] = json!(id);
            serde_json::to_string(&value).unwrap_or_else(|_| text.to_string())
        }
        Err(_) => text.to_string(),
    }
}

fn doc_title(text: &str) -> String {
    serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|v| v.get("title").and_then(Value::as_str).map(String::from))
        .unwrap_or_default()
}

fn delete_messages_tx(
    tx: &rusqlite::Transaction<'_>,
    project_id: &str,
    doc_i: i64,
) -> Result<(), String> {
    tx.execute(
        "DELETE FROM messages_fts WHERE project_id = ?1 AND doc_id = ?2",
        params![project_id, doc_i],
    )
    .map_err(|e| e.to_string())?;
    tx.execute(
        "DELETE FROM messages WHERE project_id = ?1 AND doc_id = ?2",
        params![project_id, doc_i],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

struct IndexedRow {
    role: &'static str,
    kind: &'static str,
    model: Option<String>,
    stop_reason: Option<&'static str>,
    text: String,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cache_read: Option<i64>,
    cache_write: Option<i64>,
    tool_names: Option<String>,
    raw_json: String,
}

fn stop_label(stop: Stop) -> &'static str {
    match stop {
        Stop::EndTurn => "end_turn",
        Stop::ToolUse => "tool_use",
        Stop::MaxTokens => "max_tokens",
        Stop::PauseTurn => "pause_turn",
        Stop::Refusal => "refusal",
        Stop::StopSequence => "stop_sequence",
        Stop::Other => "other",
    }
}

fn index_record(record: &Record, raw_json: String, out: &mut Vec<IndexedRow>) {
    match record {
        Record::Rewrite { records } | Record::Seed { records } => {
            // Rewrites and seeds carry the full folded conversation.
            out.clear();
            for inner in records {
                let raw = serde_json::to_string(inner).unwrap_or_default();
                index_record(inner, raw, out);
            }
        }
        Record::UserMessage { text, images, .. } => {
            let full = if images.is_empty() {
                text.clone()
            } else {
                format!("{text}\n[{} image(s)]", images.len())
            };
            out.push(IndexedRow {
                role: "user",
                kind: "user_message",
                model: None,
                stop_reason: None,
                text: full,
                input_tokens: None,
                output_tokens: None,
                cache_read: None,
                cache_write: None,
                tool_names: None,
                raw_json,
            });
        }
        Record::MidSystemMessage { text, .. } => {
            out.push(IndexedRow {
                role: "mid_system",
                kind: "mid_system_message",
                model: None,
                stop_reason: None,
                text: text.clone(),
                input_tokens: None,
                output_tokens: None,
                cache_read: None,
                cache_write: None,
                tool_names: None,
                raw_json,
            });
        }
        Record::AssistantMessage {
            model,
            content,
            stop_reason,
            usage,
            ..
        } => {
            let mut parts = Vec::new();
            let mut tools = Vec::new();
            for block in content {
                match block {
                    Block::Text { text } => {
                        if !text.is_empty() {
                            parts.push(text.clone());
                        }
                    }
                    Block::Thinking { thinking, .. } => {
                        if !thinking.is_empty() {
                            parts.push(thinking.clone());
                        }
                    }
                    Block::ToolUse { name, input, .. } => {
                        tools.push(name.clone());
                        if let Some(title) = input.get("title").and_then(Value::as_str) {
                            parts.push(format!("[tool {name}: {title}]"));
                        } else {
                            parts.push(format!("[tool {name}]"));
                        }
                        if let Some(code) = input.get("code").and_then(Value::as_str) {
                            parts.push(code.to_string());
                        }
                    }
                    Block::Compaction { content } => {
                        parts.push(content.clone());
                    }
                    Block::Image { .. }
                    | Block::RedactedThinking { .. }
                    | Block::ReasoningDetail { .. } => {}
                }
            }
            let tool_names = (!tools.is_empty()).then(|| tools.join(","));
            let model_opt = (!model.is_empty()).then(|| model.clone());
            out.push(IndexedRow {
                role: "assistant",
                kind: "assistant_message",
                model: model_opt,
                stop_reason: Some(stop_label(*stop_reason)),
                text: parts.join("\n"),
                input_tokens: Some(usage.input_tokens as i64),
                output_tokens: Some(usage.output_tokens as i64),
                cache_read: Some(usage.cache_read_input_tokens as i64),
                cache_write: Some(usage.cache_creation_input_tokens as i64),
                tool_names,
                raw_json,
            });
        }
        Record::ToolResults { results } => {
            let text = results
                .iter()
                .map(|r| {
                    if r.is_error {
                        format!("[error] {}", r.content)
                    } else {
                        r.content.clone()
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            out.push(IndexedRow {
                role: "tool_results",
                kind: "tool_results",
                model: None,
                stop_reason: None,
                text,
                input_tokens: None,
                output_tokens: None,
                cache_read: None,
                cache_write: None,
                tool_names: None,
                raw_json,
            });
        }
    }
}

fn reindex_log_tx(
    tx: &rusqlite::Transaction<'_>,
    project_id: &str,
    doc_i: i64,
    log: &str,
) -> Result<(), String> {
    delete_messages_tx(tx, project_id, doc_i)?;
    let mut rows = Vec::new();
    for line in log.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(record) = serde_json::from_str::<Record>(trimmed) {
            index_record(&record, trimmed.to_string(), &mut rows);
        }
    }
    if rows.is_empty() {
        return Ok(());
    }
    let mut insert_msg = tx
        .prepare_cached(
            "INSERT INTO messages (
                project_id, doc_id, seq, role, kind, model, stop_reason, text,
                input_tokens, output_tokens, cache_read, cache_write, tool_names, raw_json
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        )
        .map_err(|e| e.to_string())?;
    let mut insert_fts = tx
        .prepare_cached(
            "INSERT INTO messages_fts (text, project_id, doc_id, seq, role)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )
        .map_err(|e| e.to_string())?;
    for (seq, row) in rows.iter().enumerate() {
        let seq_i = seq as i64;
        insert_msg
            .execute(params![
                project_id,
                doc_i,
                seq_i,
                row.role,
                row.kind,
                row.model,
                row.stop_reason,
                row.text,
                row.input_tokens,
                row.output_tokens,
                row.cache_read,
                row.cache_write,
                row.tool_names,
                row.raw_json,
            ])
            .map_err(|e| e.to_string())?;
        if !row.text.is_empty() {
            insert_fts
                .execute(params![row.text, project_id, doc_i, seq_i, row.role])
                .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// One-time import of the previous file-per-key store under `<store>/app/` and
/// `<store>/projects/`. Leaves the legacy directories intact.
fn migrate_legacy_disk(conn: &mut Connection, store_dir: &Path) -> Result<(), String> {
    let done: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM meta WHERE key = ?1)",
            params![MIGRATION_FLAG],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if done {
        return Ok(());
    }

    let app_dir = store_dir.join("app");
    let projects_dir = store_dir.join("projects");
    if !app_dir.is_dir() && !projects_dir.is_dir() {
        conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
            params![MIGRATION_FLAG, now_ms().to_string()],
        )
        .map_err(|e| e.to_string())?;
        return Ok(());
    }

    let ts = now_ms();
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;

    if app_dir.is_dir() {
        let mut files = Vec::new();
        walk_files(&app_dir, &app_dir, &mut files)?;
        for (key, path) in files {
            if let Ok(bytes) = fs::read(&path) {
                tx.execute(
                    "INSERT OR IGNORE INTO app_kv (key, value, updated_at) VALUES (?1, ?2, ?3)",
                    params![key, bytes, ts],
                )
                .map_err(|e| e.to_string())?;
            }
        }
    }

    if projects_dir.is_dir()
        && let Ok(entries) = fs::read_dir(&projects_dir)
    {
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            let Some(project_id) = dir.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            tx.execute(
                "INSERT OR IGNORE INTO projects (id, path) VALUES (?1, ?2)",
                params![project_id, project_id],
            )
            .map_err(|e| e.to_string())?;

            let Ok(files) = fs::read_dir(&dir) else {
                continue;
            };
            for file in files.flatten() {
                let path = file.path();
                if !path.is_file() {
                    continue;
                }
                let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                let Ok(doc_id) = stem.parse::<DocId>() else {
                    continue;
                };
                let Some(ext) = path.extension().and_then(|s| s.to_str()) else {
                    continue;
                };
                let doc_i = doc_id as i64;
                if ext == "used" {
                    if let Ok(text) = fs::read_to_string(&path)
                        && let Ok(ms) = text.trim().parse::<u64>()
                    {
                        tx.execute(
                            "INSERT INTO sessions (project_id, doc_id, title, used_ms, updated_at)
                             VALUES (?1, ?2, '', ?3, ?4)
                             ON CONFLICT(project_id, doc_id) DO UPDATE SET
                               used_ms = COALESCE(sessions.used_ms, excluded.used_ms)",
                            params![project_id, doc_i, ms as i64, ts],
                        )
                        .map_err(|e| e.to_string())?;
                    }
                    continue;
                }
                if !matches!(ext, "doc" | "log" | "live" | "model" | "shared") {
                    continue;
                }
                let exists: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM slots WHERE project_id = ?1 AND doc_id = ?2 AND slot = ?3)",
                        params![project_id, doc_i, ext],
                        |r| r.get(0),
                    )
                    .unwrap_or(false);
                if exists {
                    continue;
                }
                if let Ok(text) = fs::read_to_string(&path) {
                    write_slot_tx(&tx, project_id, doc_i, ext, &text, ts)?;
                }
            }
        }
    }

    tx.execute(
        "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
        params![MIGRATION_FLAG, ts.to_string()],
    )
    .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(())
}

/// The store segment for a project path: its folder name plus a 64-bit FNV-1a
/// hash of the whole path, so two projects that share a folder name keep
/// separate ids. Matches the legacy disk store directory names exactly.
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

/// Root handle for shroom's SQLite store: owns the background writer thread,
/// shared reader connection, and hands out `AppStore`, `ProjectStore`, and
/// read-only SQL query hosts.
#[derive(Clone)]
pub struct LocalStore {
    root: PathBuf,
    db_path: PathBuf,
    reader: Arc<Mutex<Connection>>,
    writer: Arc<WriterInner>,
}

impl LocalStore {
    /// Open (or create) the SQLite store at `<dir>/shroom.db`.
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self, String> {
        let root = dir.into();
        fs::create_dir_all(&root).map_err(|e| e.to_string())?;
        let db_path = root.join(DB_FILE);
        let writer = WriterInner::new(db_path.clone())?;
        let reader = open_read_conn(&db_path)?;
        Ok(Self {
            root,
            db_path,
            reader: Arc::new(Mutex::new(reader)),
            writer,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub fn app(&self) -> AppStore {
        AppStore {
            reader: Arc::clone(&self.reader),
            writer: Arc::clone(&self.writer),
        }
    }

    pub fn store(&self, project: &Path) -> ProjectStore {
        let project_id = project_segment(project);
        let project_path = project.to_string_lossy().to_string();
        if let Ok(conn) = self.reader.lock() {
            // Only register asynchronously via write_project if missing.
            let exists: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM projects WHERE id = ?1 AND path = ?2)",
                    params![&project_id, &project_path],
                    |r| r.get(0),
                )
                .unwrap_or(true);
            drop(conn);
            if !exists {
                let _ = self.register_project(&project_id, &project_path);
            }
        }
        ProjectStore {
            project_id,
            reader: Arc::clone(&self.reader),
            writer: Arc::clone(&self.writer),
        }
    }

    fn register_project(&self, id: &str, path: &str) -> Result<(), String> {
        let conn = open_write_conn(&self.db_path)?;
        conn.execute(
            "INSERT INTO projects (id, path) VALUES (?1, ?2)
             ON CONFLICT(id) DO UPDATE SET path = excluded.path",
            params![id, path],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Atomically move `doc` (its slots, metadata, messages, and FTS entries)
    /// from `from_project` to `to_project`, keeping `doc` if free there or
    /// allocating the next free id.
    pub fn move_session(
        &self,
        from_project: &Path,
        to_project: &Path,
        doc: DocId,
    ) -> Result<DocId, String> {
        self.writer.move_session(
            project_segment(from_project),
            project_segment(to_project),
            to_project.to_string_lossy().to_string(),
            doc,
        )
    }

    pub fn flush(&self) {
        self.writer.flush();
    }

    /// Execute a read-only SQL query against the session tables (`projects`,
    /// `sessions`, `messages`, `messages_fts`, `slots`). `app_kv` and `meta`
    /// are denied by SQLite's authorizer so API keys and OAuth tokens can never
    /// be read.
    pub fn query_readonly(
        &self,
        sql: &str,
        params: &[Value],
        limit: Option<usize>,
    ) -> Result<SqlResult, String> {
        self.writer.flush();
        let trimmed = sql.trim();
        if trimmed.is_empty() {
            return Err("SQL query is empty".into());
        }
        let max_rows = limit.unwrap_or(DEFAULT_SQL_LIMIT).clamp(1, MAX_SQL_LIMIT);
        let mut conn = open_read_conn(&self.db_path)?;
        conn.authorizer(Some(readonly_authorizer))
            .map_err(|e| e.to_string())?;
        let started = Instant::now();
        conn.progress_handler(10_000, Some(move || started.elapsed() > SQL_TIMEOUT))
            .map_err(|e| e.to_string())?;

        let mut stmt = conn.prepare(trimmed).map_err(|e| e.to_string())?;
        let columns: Vec<String> = stmt.column_names().map(|s| s.to_string()).collect();
        let col_count = columns.len();
        let sql_params: Vec<SqlValue> = params.iter().map(json_to_sql).collect();
        let mut iter = stmt
            .query(rusqlite::params_from_iter(sql_params.iter()))
            .map_err(|e| e.to_string())?;

        let mut rows = Vec::new();
        let mut truncated = false;
        while let Some(row) = iter.next().map_err(|e| e.to_string())? {
            if rows.len() >= max_rows {
                truncated = true;
                break;
            }
            let mut out_row = Vec::with_capacity(col_count);
            for idx in 0..col_count {
                let value = row.get_ref(idx).map_err(|e| e.to_string())?;
                out_row.push(sql_to_json(value));
            }
            rows.push(out_row);
        }
        let row_count = rows.len();
        Ok(SqlResult {
            columns,
            rows,
            row_count,
            truncated,
        })
    }

    /// A `js` host exposing `sessions.sql` and `sessions.schema` to the model.
    pub fn sql_host(
        &self,
        project_id: impl Into<String>,
        doc_id: DocId,
    ) -> Arc<dyn shroom_js::Host> {
        Arc::new(SqlTools {
            local: self.clone(),
            project_id: project_id.into(),
            doc_id,
        })
    }
}

fn readonly_authorizer(ctx: AuthContext<'_>) -> Authorization {
    match ctx.action {
        AuthAction::Select | AuthAction::Recursive => Authorization::Allow,
        AuthAction::Read { table_name, .. } => {
            if allowed_table(table_name) {
                Authorization::Allow
            } else {
                Authorization::Deny
            }
        }
        AuthAction::Function { function_name } => {
            if function_name.eq_ignore_ascii_case("load_extension") {
                Authorization::Deny
            } else {
                Authorization::Allow
            }
        }
        // FTS5 reads PRAGMA data_version internally to validate its cache.
        AuthAction::Pragma {
            pragma_name,
            pragma_value: None,
        } if pragma_name.eq_ignore_ascii_case("data_version") => Authorization::Allow,
        _ => Authorization::Deny,
    }
}

fn allowed_table(name: &str) -> bool {
    if name.is_empty() {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "projects"
            | "sessions"
            | "slots"
            | "messages"
            | "messages_fts"
            | "sqlite_master"
            | "sqlite_schema"
    ) || lower.starts_with("messages_fts_")
}

fn json_to_sql(value: &Value) -> SqlValue {
    match value {
        Value::Null => SqlValue::Null,
        Value::Bool(b) => SqlValue::Integer(i64::from(*b)),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                SqlValue::Integer(i)
            } else if let Some(u) = n.as_u64() {
                SqlValue::Integer(u as i64)
            } else {
                SqlValue::Real(n.as_f64().unwrap_or(0.0))
            }
        }
        Value::String(s) => SqlValue::Text(s.clone()),
        Value::Array(_) | Value::Object(_) => SqlValue::Text(value.to_string()),
    }
}

fn sql_to_json(value: ValueRef<'_>) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(f) => json!(f),
        ValueRef::Text(bytes) => json!(String::from_utf8_lossy(bytes)),
        ValueRef::Blob(bytes) => json!(format!("<blob {} bytes>", bytes.len())),
    }
}

struct SqlTools {
    local: LocalStore,
    project_id: String,
    doc_id: DocId,
}

impl shroom_js::Host for SqlTools {
    fn names(&self) -> &[&'static str] {
        &["sessions.sql", "sessions.schema"]
    }

    fn target(&self, name: &str, args: &[Value]) -> String {
        if name == "sessions.sql" {
            let sql = args
                .first()
                .and_then(Value::as_str)
                .unwrap_or_default()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if sql.chars().count() > PREVIEW_CHARS {
                let cut: String = sql.chars().take(PREVIEW_CHARS).collect();
                format!("{cut}…")
            } else {
                sql
            }
        } else {
            String::new()
        }
    }

    fn timeout(&self, name: &str, _args: &[Value]) -> Option<Duration> {
        match name {
            "sessions.sql" => Some(SQL_TIMEOUT + Duration::from_secs(2)),
            _ => None,
        }
    }

    fn call<'a>(&'a self, name: &'a str, args: Vec<Value>) -> shroom_js::HostFuture<'a> {
        Box::pin(async move {
            match name {
                "sessions.schema" => {
                    let docs = sql_docs(&self.project_id, self.doc_id);
                    Ok((Value::String(docs), "schema".into()))
                }
                "sessions.sql" => {
                    let sql = args
                        .first()
                        .and_then(Value::as_str)
                        .ok_or_else(|| "sessions.sql expects a SQL string".to_string())?
                        .to_string();
                    let (params, limit) = match args.get(1) {
                        Some(Value::Array(arr)) => (arr.clone(), None),
                        Some(Value::Object(obj)) => {
                            let params = obj
                                .get("params")
                                .and_then(Value::as_array)
                                .cloned()
                                .unwrap_or_default();
                            let limit =
                                obj.get("limit").and_then(Value::as_u64).map(|n| n as usize);
                            (params, limit)
                        }
                        _ => (Vec::new(), None),
                    };
                    let local = self.local.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        local.query_readonly(&sql, &params, limit)
                    })
                    .await
                    .map_err(|e| format!("sql task failed: {e}"))??;
                    let summary = if result.truncated {
                        format!("{} rows (truncated)", result.row_count)
                    } else {
                        format!("{} rows", result.row_count)
                    };
                    let value = serde_json::to_value(result).map_err(|e| e.to_string())?;
                    Ok((value, summary))
                }
                other => Err(format!("unknown function {other}")),
            }
        })
    }
}

/// Per-project session store backed by the `slots` and `sessions` tables in
/// `shroom.db`.
#[derive(Clone)]
pub struct ProjectStore {
    project_id: String,
    reader: Arc<Mutex<Connection>>,
    writer: Arc<WriterInner>,
}

impl ProjectStore {
    pub fn project_id(&self) -> &str {
        &self.project_id
    }

    pub fn read_checked(&self, doc: DocId, slot: Slot) -> Result<Option<String>, String> {
        let key = PendingKey::Slot(self.project_id.clone(), doc, slot.extension());
        if let Some(op) = self.writer.pending_op(&key) {
            return match op {
                Op::WriteText(text) => Ok(Some(text)),
                Op::WriteBytes(bytes) => String::from_utf8(bytes)
                    .map(Some)
                    .map_err(|e| e.to_string()),
                Op::Remove => Ok(None),
                Op::WriteUsed(_) => Ok(None),
            };
        }
        let conn = self.reader.lock().map_err(|e| e.to_string())?;
        let res = conn.query_row(
            "SELECT value FROM slots WHERE project_id = ?1 AND doc_id = ?2 AND slot = ?3",
            params![&self.project_id, doc as i64, slot.extension()],
            |r| r.get::<_, String>(0),
        );
        match res {
            Ok(text) => Ok(Some(text)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(err) => Err(err.to_string()),
        }
    }

    pub fn write_checked(&self, doc: DocId, slot: Slot, text: &str) -> Result<(), String> {
        let key = PendingKey::Slot(self.project_id.clone(), doc, slot.extension());
        let seq = self.writer.enqueue(key, Op::WriteText(text.to_string()));
        self.writer.wait_for(seq)
    }

    pub fn remove_checked(&self, doc: DocId, slot: Slot) -> Result<(), String> {
        let key = PendingKey::Slot(self.project_id.clone(), doc, slot.extension());
        let seq = self.writer.enqueue(key, Op::Remove);
        self.writer.wait_for(seq)
    }

    pub fn flush(&self) {
        self.writer.flush();
    }
}

impl Store for ProjectStore {
    fn read(&self, doc: DocId, slot: Slot) -> Option<String> {
        self.read_checked(doc, slot).ok().flatten()
    }

    fn write(&self, doc: DocId, slot: Slot, text: &str) {
        let key = PendingKey::Slot(self.project_id.clone(), doc, slot.extension());
        self.writer.enqueue(key, Op::WriteText(text.to_string()));
    }

    fn remove(&self, doc: DocId, slot: Slot) {
        let key = PendingKey::Slot(self.project_id.clone(), doc, slot.extension());
        self.writer.enqueue(key, Op::Remove);
    }

    fn docs(&self, slot: Slot) -> Vec<DocId> {
        let ext = slot.extension();
        let mut found = BTreeSet::new();
        if let Ok(conn) = self.reader.lock()
            && let Ok(mut stmt) = conn.prepare(
                "SELECT doc_id FROM slots WHERE project_id = ?1 AND slot = ?2 ORDER BY doc_id ASC",
            )
            && let Ok(iter) = stmt.query_map(params![&self.project_id, ext], |r| r.get::<_, i64>(0))
        {
            for id in iter.flatten() {
                if id >= 0 {
                    found.insert(id as DocId);
                }
            }
        }
        let (added, removed) = self.writer.pending_docs(&self.project_id, ext);
        for id in added {
            found.insert(id);
        }
        for id in removed {
            found.remove(&id);
        }
        found.into_iter().collect()
    }

    fn used(&self, doc: DocId) -> Option<SystemTime> {
        let key = PendingKey::Used(self.project_id.clone(), doc);
        if let Some(op) = self.writer.pending_op(&key) {
            return match op {
                Op::WriteUsed(Some(ms)) => Some(UNIX_EPOCH + Duration::from_millis(ms)),
                Op::WriteUsed(None) | Op::Remove => None,
                _ => None,
            };
        }
        let conn = self.reader.lock().ok()?;
        let used_ms: Option<i64> = conn
            .query_row(
                "SELECT used_ms FROM sessions WHERE project_id = ?1 AND doc_id = ?2",
                params![&self.project_id, doc as i64],
                |r| r.get(0),
            )
            .ok()
            .flatten();
        if let Some(ms) = used_ms {
            return Some(UNIX_EPOCH + Duration::from_millis(ms.max(0) as u64));
        }
        let updated: Option<i64> = conn
            .query_row(
                "SELECT updated_at FROM slots WHERE project_id = ?1 AND doc_id = ?2 AND slot = 'doc'",
                params![&self.project_id, doc as i64],
                |r| r.get(0),
            )
            .ok();
        updated.map(|ms| UNIX_EPOCH + Duration::from_millis(ms.max(0) as u64))
    }

    fn set_used(&self, doc: DocId, at: SystemTime) {
        let ms = at
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let key = PendingKey::Used(self.project_id.clone(), doc);
        self.writer.enqueue(key, Op::WriteUsed(Some(ms)));
    }

    fn remove_used(&self, doc: DocId) {
        let key = PendingKey::Used(self.project_id.clone(), doc);
        self.writer.enqueue(key, Op::Remove);
    }
}

/// App-wide key-value store backed by the `app_kv` table in `shroom.db`.
#[derive(Clone)]
pub struct AppStore {
    reader: Arc<Mutex<Connection>>,
    writer: Arc<WriterInner>,
}

impl AppStore {
    fn validate_key(key: &str) -> Result<(), String> {
        if key.is_empty() || key.starts_with('/') || key.ends_with('/') || key.contains('\0') {
            return Err(format!("invalid app store key: {key:?}"));
        }
        for seg in key.split('/') {
            if seg.is_empty() || seg == "." || seg == ".." {
                return Err(format!("invalid app store key segment in {key:?}"));
            }
        }
        Ok(())
    }

    pub fn get(&self, key: &str) -> Option<String> {
        let bytes = self.get_bytes(key)?;
        String::from_utf8(bytes).ok()
    }

    pub fn get_bytes(&self, key: &str) -> Option<Vec<u8>> {
        Self::validate_key(key).ok()?;
        let pkey = PendingKey::App(key.to_string());
        if let Some(op) = self.writer.pending_op(&pkey) {
            return match op {
                Op::WriteBytes(bytes) => Some(bytes),
                Op::WriteText(text) => Some(text.into_bytes()),
                Op::Remove => None,
                Op::WriteUsed(_) => None,
            };
        }
        let conn = self.reader.lock().ok()?;
        conn.query_row(
            "SELECT value FROM app_kv WHERE key = ?1",
            params![key],
            |r| r.get::<_, Vec<u8>>(0),
        )
        .ok()
    }

    pub fn set(&self, key: &str, value: &str) {
        self.set_bytes(key, value.as_bytes());
    }

    pub fn set_checked(&self, key: &str, value: &str) -> Result<(), String> {
        self.set_bytes_checked(key, value.as_bytes())
    }

    pub fn set_bytes(&self, key: &str, value: &[u8]) {
        if Self::validate_key(key).is_ok() {
            self.writer.enqueue(
                PendingKey::App(key.to_string()),
                Op::WriteBytes(value.to_vec()),
            );
        }
    }

    pub fn set_bytes_checked(&self, key: &str, value: &[u8]) -> Result<(), String> {
        Self::validate_key(key)?;
        let seq = self.writer.enqueue(
            PendingKey::App(key.to_string()),
            Op::WriteBytes(value.to_vec()),
        );
        self.writer.wait_for(seq)
    }

    pub fn remove(&self, key: &str) {
        if Self::validate_key(key).is_ok() {
            self.writer
                .enqueue(PendingKey::App(key.to_string()), Op::Remove);
        }
    }

    pub fn remove_many(&self, keys: &[String]) -> Result<(), String> {
        let mut last = None;
        for key in keys {
            Self::validate_key(key)?;
            last = Some(
                self.writer
                    .enqueue(PendingKey::App(key.to_string()), Op::Remove),
            );
        }
        if let Some(seq) = last {
            self.writer.wait_for(seq)?;
        }
        Ok(())
    }

    pub fn keys_with_prefix(&self, prefix: &str) -> Result<Vec<String>, String> {
        let mut keys = BTreeSet::new();
        let conn = self.reader.lock().map_err(|e| e.to_string())?;
        let mut stmt = conn
            .prepare("SELECT key FROM app_kv ORDER BY key ASC")
            .map_err(|e| e.to_string())?;
        let iter = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        for row in iter {
            let key = row.map_err(|e| e.to_string())?;
            if key.starts_with(prefix) {
                keys.insert(key);
            }
        }
        drop(stmt);
        drop(conn);

        let (added, removed) = self.writer.pending_app_keys();
        for key in added {
            if key.starts_with(prefix) {
                keys.insert(key);
            }
        }
        for key in removed {
            keys.remove(&key);
        }
        Ok(keys.into_iter().collect())
    }

    pub fn flush(&self) {
        self.writer.flush();
    }
}

fn decode_segment(seg: &str) -> String {
    let bytes = seg.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (from_hex(bytes[i + 1]), from_hex(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn from_hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn walk_files(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) -> Result<(), String> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.to_string()),
    };
    let mut seen = HashSet::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            walk_files(root, &path, out)?;
        } else if path.is_file()
            && let Ok(rel) = path.strip_prefix(root)
        {
            let parts: Vec<String> = rel
                .components()
                .filter_map(|c| c.as_os_str().to_str().map(decode_segment))
                .collect();
            if !parts.is_empty() {
                let key = parts.join("/");
                if seen.insert(key.clone()) {
                    out.push((key, path));
                }
            }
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
            std::env::temp_dir().join(format!("shroom-sqlite-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn app_store_read_your_writes_and_persists_across_reopen() {
        let dir = temp_dir("app-rw");
        let local = LocalStore::open(&dir).unwrap();
        let app = local.app();
        app.set("settings", "{\"a\":1}");
        app.set_bytes("ext/demo.wasm", b"\0asm");
        assert_eq!(app.get("settings").as_deref(), Some("{\"a\":1}"));
        assert_eq!(
            app.get_bytes("ext/demo.wasm").as_deref(),
            Some(b"\0asm".as_slice())
        );
        assert_eq!(
            app.keys_with_prefix("ext/").unwrap(),
            vec!["ext/demo.wasm".to_string()]
        );
        app.set("keys", "{\"SECRET\":\"nope\"}");
        app.flush();

        drop(local);
        let reopened = LocalStore::open(&dir).unwrap();
        let app = reopened.app();
        assert_eq!(app.get("settings").as_deref(), Some("{\"a\":1}"));
        assert_eq!(app.get("keys").as_deref(), Some("{\"SECRET\":\"nope\"}"));
        app.remove("settings");
        assert_eq!(app.get("settings"), None);
        app.flush();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_invalid_app_keys() {
        let dir = temp_dir("bad-keys");
        let local = LocalStore::open(&dir).unwrap();
        let app = local.app();
        assert!(app.set_checked("", "x").is_err());
        assert!(app.set_checked("/lead", "x").is_err());
        assert!(app.set_checked("trail/", "x").is_err());
        assert!(app.set_checked("a/../b", "x").is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_indexing_fts_and_readonly_security() {
        let dir = temp_dir("sql");
        let local = LocalStore::open(&dir).unwrap();
        let app = local.app();
        app.set_checked("keys", "{\"API_KEY\":\"supersecret\"}")
            .unwrap();

        let proj = Path::new("/home/fox/Project/shroom");
        let store = local.store(proj);
        store
            .write_checked(
                1,
                Slot::Document,
                r#"{"id":1,"title":"Migrate to SQLite","body":"hi"}"#,
            )
            .unwrap();
        let log = concat!(
            r#"{"kind":"user_message","text":"let us switch to sqlite with FTS5 search"}"#,
            "\n",
            r#"{"kind":"assistant_message","model":"claude-sonnet","content":[{"type":"text","text":"Done switching storage engine"}],"stop_reason":"end_turn","usage":{"input_tokens":100,"output_tokens":40}}"#,
            "\n",
        );
        store.write_checked(1, Slot::Log, log).unwrap();

        // FTS5 search works and returns matching turn.
        let res = local
            .query_readonly(
                "SELECT m.doc_id, m.seq, m.role, m.model, m.input_tokens FROM messages_fts f JOIN messages m USING (project_id, doc_id, seq) WHERE messages_fts MATCH ? ORDER BY bm25(messages_fts)",
                &[json!("sqlite")],
                None,
            )
            .unwrap();
        assert_eq!(res.row_count, 1);
        assert_eq!(res.rows[0][0], json!(1));
        assert_eq!(res.rows[0][2], json!("user"));

        // Assistant usage is queryable.
        let usage = local
            .query_readonly(
                "SELECT SUM(input_tokens), SUM(output_tokens) FROM messages WHERE role = 'assistant'",
                &[],
                None,
            )
            .unwrap();
        assert_eq!(usage.rows[0], vec![json!(100), json!(40)]);

        // Secrets in app_kv and meta are blocked.
        assert!(
            local
                .query_readonly("SELECT * FROM app_kv", &[], None)
                .is_err()
        );
        assert!(
            local
                .query_readonly("SELECT * FROM meta", &[], None)
                .is_err()
        );
        // Mutations are blocked.
        assert!(
            local
                .query_readonly("DELETE FROM sessions", &[], None)
                .is_err()
        );
        assert!(
            local
                .query_readonly("PRAGMA journal_mode = DELETE", &[], None)
                .is_err()
        );

        // Atomic move across projects moves slots, session row, messages, and FTS.
        let other = Path::new("/home/fox/Project/other");
        let moved = local.move_session(proj, other, 1).unwrap();
        assert_eq!(moved, 1);
        assert!(store.read(1, Slot::Document).is_none());
        let other_store = local.store(other);
        assert!(other_store.read(1, Slot::Document).is_some());
        let moved_fts = local
            .query_readonly(
                "SELECT project_id FROM messages_fts WHERE messages_fts MATCH 'sqlite'",
                &[],
                None,
            )
            .unwrap();
        assert_eq!(moved_fts.rows[0][0], json!(project_segment(other)));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrates_legacy_disk_store_files() {
        let dir = temp_dir("migrate");
        fs::create_dir_all(dir.join("app/ext")).unwrap();
        fs::write(dir.join("app/settings"), b"{\"theme\":\"dark\"}").unwrap();
        fs::write(dir.join("app/ext/goal.wasm"), b"\0asm").unwrap();
        let seg = project_segment(Path::new("/home/fox/demo"));
        let pdir = dir.join("projects").join(&seg);
        fs::create_dir_all(&pdir).unwrap();
        fs::write(
            pdir.join("7.doc"),
            r#"{"id":7,"title":"Old session","body":"x"}"#,
        )
        .unwrap();
        fs::write(
            pdir.join("7.log"),
            r#"{"kind":"user_message","text":"legacy hello world"}"#,
        )
        .unwrap();
        fs::write(pdir.join("7.used"), "1700000000000").unwrap();

        let local = LocalStore::open(&dir).unwrap();
        assert_eq!(
            local.app().get("settings").as_deref(),
            Some("{\"theme\":\"dark\"}")
        );
        assert_eq!(
            local.app().get_bytes("ext/goal.wasm").as_deref(),
            Some(b"\0asm".as_slice())
        );
        let store = local.store(Path::new("/home/fox/demo"));
        assert!(store.read(7, Slot::Document).is_some());
        assert_eq!(
            store.used(7),
            Some(UNIX_EPOCH + Duration::from_millis(1_700_000_000_000))
        );
        let fts = local
            .query_readonly(
                "SELECT doc_id FROM messages_fts WHERE messages_fts MATCH 'legacy'",
                &[],
                None,
            )
            .unwrap();
        assert_eq!(fts.rows[0][0], json!(7));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sql_host_exposes_schema_and_limits_rows_and_multi_handle_wal_works() {
        let dir = temp_dir("host-wal");
        let local_a = LocalStore::open(&dir).unwrap();
        let local_b = LocalStore::open(&dir).unwrap();
        let proj = Path::new("/home/fox/wal");
        let seg = project_segment(proj);

        let store_a = local_a.store(proj);
        for id in 1..=5 {
            store_a
                .write_checked(
                    id,
                    Slot::Document,
                    &serde_json::json!({"id": id, "title": format!("Session {id}"), "body": "b"})
                        .to_string(),
                )
                .unwrap();
        }
        // Second handle immediately observes committed writes from the first.
        let store_b = local_b.store(proj);
        assert_eq!(store_b.docs(Slot::Document), vec![1, 2, 3, 4, 5]);

        let host = local_b.sql_host(&seg, 1);
        assert_eq!(host.names(), &["sessions.sql", "sessions.schema"]);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (schema, _) = host.call("sessions.schema", vec![]).await.unwrap();
            assert!(schema.as_str().unwrap().contains(&seg));

            let (val, summary) = host
                .call(
                    "sessions.sql",
                    vec![
                        json!("SELECT doc_id, title FROM sessions WHERE project_id = ? ORDER BY doc_id"),
                        json!({"params": [seg], "limit": 2}),
                    ],
                )
                .await
                .unwrap();
            assert_eq!(val["row_count"], json!(2));
            assert_eq!(val["truncated"], json!(true));
            assert!(summary.contains("truncated"));

            assert!(
                host.call("sessions.sql", vec![json!("SELECT * FROM app_kv")])
                    .await
                    .is_err()
            );
        });

        let _ = fs::remove_dir_all(&dir);
    }
}
