//! Where a session keeps its files.
//!
//! The engine never names a path: it asks a [`Store`] for the conversation it
//! is running (what the model sees) and for the run in flight. Today that is
//! one file per slot; a stream-backed store writes the same text as entries,
//! and nothing above it changes.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use shroom_core::DocId;

/// Which side of a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Slot {
    /// A run in flight: what it has shown so far, until it ends and its
    /// answer joins the session.
    Live,
    /// The conversation as records: one line per prompt, answer or tool
    /// result, in the order they happened (see crate::transcript).
    Log,
    /// The session's key on the mesh, for a session shared with another app.
    /// Its presence is what makes a session shared.
    Shared,
    /// The rendered document (title and transcript) as JSON.
    Document,
    /// The model and thinking level this session last used, as JSON.
    Model,
}

impl Slot {
    /// File extension: `<doc>.doc`, `<doc>.live`, `<doc>.log`, etc.
    pub fn extension(self) -> &'static str {
        match self {
            Slot::Live => "live",
            Slot::Log => "log",
            Slot::Shared => "shared",
            Slot::Document => "doc",
            Slot::Model => "model",
        }
    }
}

/// Where sessions are kept. Text in, text out: the caller owns the format, so
/// the same store serves a transcript log and a rendered document.
pub trait Store: Send + Sync {
    fn read(&self, doc: DocId, slot: Slot) -> Option<String>;
    /// Durable: a crash leaves this write or the one before it, never half.
    fn write(&self, doc: DocId, slot: Slot, text: &str);
    fn remove(&self, doc: DocId, slot: Slot);
    /// Every doc with something in `slot`, ascending.
    fn docs(&self, slot: Slot) -> Vec<DocId>;
    /// When the session was last used; defaults to the document file's mtime
    /// for file stores, and is stored beside the document for stream stores.
    fn used(&self, _doc: DocId) -> Option<std::time::SystemTime> {
        None
    }
    fn set_used(&self, _doc: DocId, _at: std::time::SystemTime) {}
    fn remove_used(&self, _doc: DocId) {}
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

    fn used(&self, doc: DocId) -> Option<std::time::SystemTime> {
        let path = self.path(doc, Slot::Document);
        std::fs::metadata(path).ok()?.modified().ok()
    }
}

/// In memory: tests, and the shape a stream-backed store takes.
#[derive(Default)]
pub struct Memory {
    slots: Mutex<HashMap<(DocId, Slot), String>>,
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
