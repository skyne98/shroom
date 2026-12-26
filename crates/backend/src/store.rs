//! Where a session keeps its data.
//!
//! Blob slots (`doc`, `live`, `model`, `shared`) are exact key-value strings.
//! The transcript log is a separate line-oriented sequence so stores backed by
//! a normalized table (SQLite) never masquerade behind blob-slot semantics and
//! callers can append only new lines.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use shroom_core::DocId;

/// Non-log blob sides of a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Slot {
    /// A run in flight: what it has shown so far, until it ends and its
    /// answer joins the session.
    Live,
    /// The session's key on the mesh, for a session shared with another app.
    /// Its presence is what makes a session shared.
    Shared,
    /// The rendered document (title and transcript) as JSON.
    Document,
    /// The model and thinking level this session last used, as JSON.
    Model,
}

impl Slot {
    /// File extension: `<doc>.doc`, `<doc>.live`, `<doc>.model`, etc.
    pub fn extension(self) -> &'static str {
        match self {
            Slot::Live => "live",
            Slot::Shared => "shared",
            Slot::Document => "doc",
            Slot::Model => "model",
        }
    }
}

/// Where sessions are kept: blob slots plus an ordered, line-oriented
/// transcript log.
pub trait Store: Send + Sync {
    /// `true` when this store already buffers writes asynchronously with a
    /// read-your-writes overlay, so callers need not wrap it in a second
    /// background writer thread.
    fn is_async(&self) -> bool {
        false
    }

    /// Block until any buffered writes have landed.
    fn flush(&self) {}

    fn read(&self, doc: DocId, slot: Slot) -> Option<String>;
    /// Durable: a crash leaves this write or the one before it, never half.
    fn write(&self, doc: DocId, slot: Slot, text: &str);
    fn remove(&self, doc: DocId, slot: Slot);
    /// Every doc with something in `slot`, ascending.
    fn docs(&self, slot: Slot) -> Vec<DocId>;

    /// Read the session's transcript log as canonical `\n`-terminated JSONL
    /// lines, or `None` when absent or empty.
    fn read_log(&self, doc: DocId) -> Option<String>;
    /// Replace the session's transcript log with `lines` (one JSONL line per
    /// entry). Empty/whitespace-only entries are ignored; an empty log removes
    /// stored rows.
    fn write_log(&self, doc: DocId, lines: &[String]);
    /// Fast-path append when the store's current log has exact length
    /// `base_seq`. Returns `false` if the store does not support fast append
    /// or `base_seq` does not match, so the caller can fall back to
    /// `write_log`.
    fn append_log(&self, _doc: DocId, _base_seq: usize, _lines: &[String]) -> bool {
        false
    }
    fn remove_log(&self, doc: DocId);
    /// Every doc with a non-empty transcript log, ascending.
    fn log_docs(&self) -> Vec<DocId>;

    /// When the session was last used; defaults to the document file's mtime
    /// for file stores, and is stored beside the document for stream stores.
    fn used(&self, _doc: DocId) -> Option<std::time::SystemTime> {
        None
    }
    fn set_used(&self, _doc: DocId, _at: std::time::SystemTime) {}
    fn remove_used(&self, _doc: DocId) {}
}

fn normalize_log_lines(lines: &[String]) -> Vec<&str> {
    lines
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect()
}

fn join_log_lines(lines: &[&str]) -> String {
    let mut out = String::new();
    for line in lines {
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// One file per slot under `dir`, written durably (the layout sessions have
/// always had, so an install keeps its history).
pub struct Directory {
    dir: PathBuf,
}

impl Directory {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn path(&self, doc: DocId, slot: Slot) -> PathBuf {
        self.dir.join(format!("{doc}.{}", slot.extension()))
    }

    pub fn log_path(&self, doc: DocId) -> PathBuf {
        self.dir.join(format!("{doc}.log"))
    }
}

impl Store for Directory {
    fn read(&self, doc: DocId, slot: Slot) -> Option<String> {
        std::fs::read_to_string(self.path(doc, slot)).ok()
    }

    fn write(&self, doc: DocId, slot: Slot, text: &str) {
        let path = self.path(doc, slot);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = crate::write_durably(&path, text.as_bytes());
    }

    fn remove(&self, doc: DocId, slot: Slot) {
        let _ = std::fs::remove_file(self.path(doc, slot));
    }

    fn docs(&self, slot: Slot) -> Vec<DocId> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut found: Vec<DocId> = entries
            .flatten()
            .filter(|entry| {
                entry
                    .path()
                    .extension()
                    .is_some_and(|ext| ext == slot.extension())
            })
            .filter_map(|entry| entry.path().file_stem()?.to_str()?.parse::<DocId>().ok())
            .collect();
        found.sort_unstable();
        found
    }

    fn read_log(&self, doc: DocId) -> Option<String> {
        let text = std::fs::read_to_string(self.log_path(doc)).ok()?;
        let lines: Vec<&str> = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        (!lines.is_empty()).then(|| join_log_lines(&lines))
    }

    fn write_log(&self, doc: DocId, lines: &[String]) {
        let normalized = normalize_log_lines(lines);
        if normalized.is_empty() {
            self.remove_log(doc);
            return;
        }
        let path = self.log_path(doc);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let text = join_log_lines(&normalized);
        let _ = crate::write_durably(&path, text.as_bytes());
    }

    fn remove_log(&self, doc: DocId) {
        let _ = std::fs::remove_file(self.log_path(doc));
    }

    fn log_docs(&self) -> Vec<DocId> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut found: Vec<DocId> = entries
            .flatten()
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "log"))
            .filter_map(|entry| entry.path().file_stem()?.to_str()?.parse::<DocId>().ok())
            .collect();
        found.sort_unstable();
        found
    }

    fn used(&self, doc: DocId) -> Option<std::time::SystemTime> {
        let path = self.path(doc, Slot::Document);
        std::fs::metadata(path).ok()?.modified().ok()
    }
}

/// In memory: tests, and the shape a stream-backed store takes.
#[derive(Default)]
pub struct Memory {
    slots: Mutex<HashMap<(DocId, Slot), String>>,
    logs: Mutex<HashMap<DocId, Vec<String>>>,
    used: Mutex<HashMap<DocId, std::time::SystemTime>>,
}

impl Memory {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
}

impl Store for Memory {
    fn read(&self, doc: DocId, slot: Slot) -> Option<String> {
        self.slots.lock().ok()?.get(&(doc, slot)).cloned()
    }

    fn write(&self, doc: DocId, slot: Slot, text: &str) {
        if let Ok(mut slots) = self.slots.lock() {
            slots.insert((doc, slot), text.to_string());
        }
    }

    fn remove(&self, doc: DocId, slot: Slot) {
        if let Ok(mut slots) = self.slots.lock() {
            slots.remove(&(doc, slot));
        }
    }

    fn docs(&self, slot: Slot) -> Vec<DocId> {
        let Ok(slots) = self.slots.lock() else {
            return Vec::new();
        };
        let mut found: Vec<DocId> = slots
            .keys()
            .filter(|(_, which)| *which == slot)
            .map(|(doc, _)| *doc)
            .collect();
        found.sort_unstable();
        found
    }

    fn read_log(&self, doc: DocId) -> Option<String> {
        let logs = self.logs.lock().ok()?;
        let lines = logs.get(&doc)?;
        if lines.is_empty() {
            return None;
        }
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        Some(join_log_lines(&refs))
    }

    fn write_log(&self, doc: DocId, lines: &[String]) {
        let normalized = normalize_log_lines(lines);
        if let Ok(mut logs) = self.logs.lock() {
            if normalized.is_empty() {
                logs.remove(&doc);
            } else {
                logs.insert(doc, normalized.into_iter().map(ToOwned::to_owned).collect());
            }
        }
    }

    fn append_log(&self, doc: DocId, base_seq: usize, lines: &[String]) -> bool {
        let Ok(mut logs) = self.logs.lock() else {
            return false;
        };
        let normalized = normalize_log_lines(lines);
        match logs.get_mut(&doc) {
            Some(existing) if existing.len() == base_seq => {
                existing.extend(normalized.into_iter().map(ToOwned::to_owned));
                true
            }
            None if base_seq == 0 => {
                if !normalized.is_empty() {
                    logs.insert(doc, normalized.into_iter().map(ToOwned::to_owned).collect());
                }
                true
            }
            _ => false,
        }
    }

    fn remove_log(&self, doc: DocId) {
        if let Ok(mut logs) = self.logs.lock() {
            logs.remove(&doc);
        }
    }

    fn log_docs(&self) -> Vec<DocId> {
        let Ok(logs) = self.logs.lock() else {
            return Vec::new();
        };
        let mut found: Vec<DocId> = logs
            .iter()
            .filter(|(_, lines)| !lines.is_empty())
            .map(|(doc, _)| *doc)
            .collect();
        found.sort_unstable();
        found
    }

    fn used(&self, doc: DocId) -> Option<std::time::SystemTime> {
        self.used.lock().ok()?.get(&doc).copied()
    }

    fn set_used(&self, doc: DocId, at: std::time::SystemTime) {
        if let Ok(mut used) = self.used.lock() {
            used.insert(doc, at);
        }
    }

    fn remove_used(&self, doc: DocId) {
        if let Ok(mut used) = self.used.lock() {
            used.remove(&doc);
        }
    }
}
