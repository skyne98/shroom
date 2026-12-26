//! Durable, multi-process-safe SQLite storage for shroom.
//!
//! One database file at `<data_dir>/store/shroom.db` (WAL mode, `NORMAL` sync,
//! `busy_timeout = 5000`), with:
//! - `app_kv`: app-wide key-value pairs (`settings`, `keys`, `limits`,
//!   `ext/<id>.wasm`, `ext-state/<id>`, `agent/<scope>/<id>`, ...).
//! - `projects`: project ids (`project_segment(path)`) and their paths.
//! - `sessions`: one indexed row per session (`title`, `used_ms`, `updated_at`).
//! - `slots`: blob session slots (`doc`, `live`, `model`, `shared`).
//! - `messages` + `messages_fts`: lossless transcript log (`is_log = 1`) and
//!   external-content FTS5 search index (`active = 1`).
//!
//! Module layout:
//! - `writer`: single background writer thread with typed coalescing maps.
//! - `schema`: connection pragmas, DDL, and `PRAGMA user_version` migrations.
//! - `transcript_store`: lossless append, prefix-diff replace, `Rewrite`/`Seed`, read.
//! - `move_session`: atomic cross-project moves and shared `prune_session_tx`.
//! - `sql_tool`: read-only authorizer and `sessions.sql` / `sessions.schema` host.
//! - `legacy`: one-time import from the previous file-per-key disk store.

mod legacy;
mod move_session;
mod schema;
mod sql_tool;
mod transcript_store;
mod writer;

#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, params};
use serde_json::Value;
use shroom_core::DocId;

use crate::store::{Slot, Store};

pub use sql_tool::{SQL_DOCS, SqlResult, sql_docs};

use schema::open_read_conn;
use sql_tool::SqlTools;
use writer::{DocKey, LogOverlay, SlotKey, WriterInner};

const DB_FILE: &str = "shroom.db";

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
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

fn to_arc_lines(lines: &[String]) -> Vec<Arc<str>> {
    lines
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(Arc::from)
        .collect()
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
            let exists: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM projects WHERE id = ?1 AND path = ?2)",
                    params![&project_id, &project_path],
                    |r| r.get(0),
                )
                .unwrap_or(false);
            drop(conn);
            if !exists {
                self.writer
                    .enqueue_project(project_id.clone(), project_path);
            }
        }
        ProjectStore {
            project_id,
            reader: Arc::clone(&self.reader),
            writer: Arc::clone(&self.writer),
        }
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
        sql_tool::query_readonly(self, sql, params, limit)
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

/// Per-project session store backed by `slots`, `sessions`, and `messages` in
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

    fn slot_key(&self, doc: DocId, slot: Slot) -> SlotKey {
        SlotKey {
            project_id: self.project_id.clone(),
            doc_id: doc,
            slot: slot.extension(),
        }
    }

    fn doc_key(&self, doc: DocId) -> DocKey {
        DocKey {
            project_id: self.project_id.clone(),
            doc_id: doc,
        }
    }

    pub fn read_checked(&self, doc: DocId, slot: Slot) -> Result<Option<String>, String> {
        let key = self.slot_key(doc, slot);
        if let Some(pending) = self.writer.pending_slot(&key) {
            return Ok(pending.map(|s| s.to_string()));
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
        let seq = self
            .writer
            .enqueue_slot(self.slot_key(doc, slot), Some(Arc::from(text)));
        self.writer.wait_for(seq)
    }

    pub fn remove_checked(&self, doc: DocId, slot: Slot) -> Result<(), String> {
        let seq = self.writer.enqueue_slot(self.slot_key(doc, slot), None);
        self.writer.wait_for(seq)
    }

    pub fn read_log_checked(&self, doc: DocId) -> Result<Option<String>, String> {
        let key = self.doc_key(doc);
        match self.writer.pending_log_overlay(&key) {
            LogOverlay::Exact(val) => return Ok(val),
            LogOverlay::PendingAppend(seq) => self.writer.wait_for(seq)?,
            LogOverlay::None => {}
        }
        let conn = self.reader.lock().map_err(|e| e.to_string())?;
        transcript_store::read_log_from_conn(&conn, &self.project_id, doc as i64)
    }

    pub fn write_log_checked(&self, doc: DocId, lines: &[String]) -> Result<(), String> {
        let seq = self
            .writer
            .enqueue_log_replace(self.doc_key(doc), to_arc_lines(lines));
        self.writer.wait_for(seq)
    }

    /// Fast-path append that commits and verifies `base_seq` inside SQLite.
    /// Returns `Ok(false)` when `base_seq` does not match the stored log.
    pub fn append_log_checked(
        &self,
        doc: DocId,
        base_seq: usize,
        lines: &[String],
    ) -> Result<bool, String> {
        let arc_lines = to_arc_lines(lines);
        if arc_lines.is_empty() {
            return Ok(true);
        }
        let Some(seq) =
            self.writer
                .enqueue_log_append(self.doc_key(doc), base_seq as i64, arc_lines)
        else {
            return Ok(false);
        };
        match self.writer.wait_for(seq) {
            Ok(()) => Ok(true),
            Err(err) if err.starts_with("log sequence mismatch") => Ok(false),
            Err(err) => Err(err),
        }
    }

    pub fn remove_log_checked(&self, doc: DocId) -> Result<(), String> {
        let seq = self.writer.enqueue_log_remove(self.doc_key(doc));
        self.writer.wait_for(seq)
    }

    pub fn flush(&self) {
        self.writer.flush();
    }
}

impl Store for ProjectStore {
    fn is_async(&self) -> bool {
        true
    }

    fn flush(&self) {
        self.writer.flush();
    }

    fn read(&self, doc: DocId, slot: Slot) -> Option<String> {
        self.read_checked(doc, slot).ok().flatten()
    }

    fn write(&self, doc: DocId, slot: Slot, text: &str) {
        self.writer
            .enqueue_slot(self.slot_key(doc, slot), Some(Arc::from(text)));
    }

    fn remove(&self, doc: DocId, slot: Slot) {
        self.writer.enqueue_slot(self.slot_key(doc, slot), None);
    }

    fn docs(&self, slot: Slot) -> Vec<DocId> {
        let ext = slot.extension();
        let mut found = BTreeSet::new();
        if let Ok(conn) = self.reader.lock()
            && let Ok(mut stmt) = conn.prepare_cached(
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
        let (added, removed) = self.writer.pending_slot_docs(&self.project_id, ext);
        for id in added {
            found.insert(id);
        }
        for id in removed {
            found.remove(&id);
        }
        found.into_iter().collect()
    }

    fn read_log(&self, doc: DocId) -> Option<String> {
        self.read_log_checked(doc).ok().flatten()
    }

    fn write_log(&self, doc: DocId, lines: &[String]) {
        self.writer
            .enqueue_log_replace(self.doc_key(doc), to_arc_lines(lines));
    }

    fn append_log(&self, doc: DocId, base_seq: usize, lines: &[String]) -> bool {
        let arc_lines = to_arc_lines(lines);
        if arc_lines.is_empty() {
            return true;
        }
        self.writer
            .enqueue_log_append(self.doc_key(doc), base_seq as i64, arc_lines)
            .is_some()
    }

    fn remove_log(&self, doc: DocId) {
        self.writer.enqueue_log_remove(self.doc_key(doc));
    }

    fn log_docs(&self) -> Vec<DocId> {
        let mut found = BTreeSet::new();
        if let Ok(conn) = self.reader.lock()
            && let Ok(mut stmt) = conn.prepare_cached(
                "SELECT doc_id FROM messages WHERE project_id = ?1 AND is_log = 1 GROUP BY doc_id ORDER BY doc_id ASC",
            )
            && let Ok(iter) = stmt.query_map(params![&self.project_id], |r| r.get::<_, i64>(0))
        {
            for id in iter.flatten() {
                if id >= 0 {
                    found.insert(id as DocId);
                }
            }
        }
        let (added, removed) = self.writer.pending_log_docs(&self.project_id);
        for id in added {
            found.insert(id);
        }
        for id in removed {
            found.remove(&id);
        }
        found.into_iter().collect()
    }

    fn used(&self, doc: DocId) -> Option<SystemTime> {
        let key = self.doc_key(doc);
        if let Some(ms) = self.writer.pending_used(&key) {
            return ms.map(|v| UNIX_EPOCH + Duration::from_millis(v));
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
        self.writer.enqueue_used(self.doc_key(doc), Some(ms));
    }

    fn remove_used(&self, doc: DocId) {
        self.writer.enqueue_used(self.doc_key(doc), None);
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
        if let Some(pending) = self.writer.pending_app(key) {
            return pending.map(|b| b.to_vec());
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
            self.writer
                .enqueue_app(key.to_string(), Some(Arc::from(value)));
        }
    }

    pub fn set_bytes_checked(&self, key: &str, value: &[u8]) -> Result<(), String> {
        Self::validate_key(key)?;
        let seq = self
            .writer
            .enqueue_app(key.to_string(), Some(Arc::from(value)));
        self.writer.wait_for(seq)
    }

    pub fn remove(&self, key: &str) {
        if Self::validate_key(key).is_ok() {
            self.writer.enqueue_app(key.to_string(), None);
        }
    }

    pub fn remove_many(&self, keys: &[String]) -> Result<(), String> {
        let mut last = None;
        for key in keys {
            Self::validate_key(key)?;
            last = Some(self.writer.enqueue_app(key.clone(), None));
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
            .prepare_cached("SELECT key FROM app_kv ORDER BY key ASC")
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
