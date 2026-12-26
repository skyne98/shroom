//! The engine: executes [`Effect`]s. File-backed for now.
//!
//! ponytail: synchronous and in-process, one JSON file per doc. Swap in a
//! tokio task + socket transport when the backend has to outlive the UI.

mod agent;
pub mod agents;
pub mod compact;
pub mod git;
mod provider;
pub mod sqlite;
pub mod store;
pub mod transcript;
mod workspace;

pub use agent::{Agent, IDLE_PROGRAMS, Inbox, JsTool, Run, Update, drain, js_mcp_tools};
pub use agents::Agents;
pub use compact::{Compactor, Summarizer};
pub use provider::{Provider, Shared as SharedProvider};
pub use sqlite::{
    AppStore, LocalStore, ProjectStore, SQL_DOCS, SqlResult, project_segment, sql_docs,
};
pub use store::{Directory, Slot, Store};
pub use tokio_util::sync::CancellationToken;
pub use workspace::{Checkout, Git, Workspace};

/// Write `bytes` to `path` so that a crash or a power cut leaves either the
/// old file or the new one, never an empty or half-written one: the data is
/// flushed before the rename that makes it the file, and the rename before
/// this returns. (Without the flush, XFS and ext4 can keep the rename and
/// lose the data, leaving a file of zeros where a session was.)
pub fn write_durably(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    // Already this. Resuming an untouched session rewrites its whole document,
    // and on a busy disk each flush is a journal push: two of them (the data,
    // then the directory) held launch for minutes behind a nix build.
    if fs::read(path).is_ok_and(|old| old == bytes) {
        return Ok(());
    }
    let partial = path.with_extension(match path.extension() {
        Some(ext) => format!("{}.part", ext.to_string_lossy()),
        None => "part".into(),
    });
    let mut file = fs::File::create(&partial)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&partial, path)?;
    if let Some(dir) = path.parent()
        && let Ok(dir) = fs::File::open(if dir.as_os_str().is_empty() {
            Path::new(".")
        } else {
            dir
        })
    {
        let _ = dir.sync_all();
    }
    Ok(())
}

use std::fs;
use std::path::{Path, PathBuf};

use shroom_client::Backend;
use shroom_core::{Doc, DocId, Effect, Event};

pub struct Files {
    dir: PathBuf,
}

impl Files {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// `$XDG_DATA_HOME/shroom`, falling back to `~/.local/share/shroom`.
    pub fn default_dir() -> PathBuf {
        let base = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".local/share")))
            .unwrap_or_else(|| PathBuf::from("."));
        adopt(&base.join("smash"), &base.join("shroom"))
    }

    fn path(&self, id: DocId) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    fn load(&self) -> Result<Vec<Doc>, String> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err.to_string()),
        };
        // Only `<id>.json` files are documents. Anything else in the data dir
        // (settings, caches) is skipped, and one unreadable document is skipped
        // too: failing the whole load once made the app start empty and
        // overwrite real sessions.
        let mut docs = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let is_doc = path.extension().is_some_and(|ext| ext == "json")
                && path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .is_some_and(|stem| stem.parse::<DocId>().is_ok());
            if !is_doc {
                continue;
            }
            let parsed = fs::read(&path)
                .map_err(|e| e.to_string())
                .and_then(|bytes| serde_json::from_slice::<Doc>(&bytes).map_err(|e| e.to_string()));
            match parsed {
                Ok(doc) => docs.push(doc),
                Err(err) => eprintln!("shroom: skipping {}: {err}", path.display()),
            }
        }
        docs.sort_by_key(|doc: &Doc| doc.id);
        Ok(docs)
    }

    fn exec_inner(&mut self, effect: Effect) -> Result<Event, String> {
        match effect {
            Effect::Load => Ok(Event::Loaded(self.load()?)),
            Effect::Save(doc) => {
                fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
                let bytes = serde_json::to_vec_pretty(&doc).map_err(|e| e.to_string())?;
                // A crash or a power cut mid-save never leaves half a session.
                write_durably(&self.path(doc.id), &bytes).map_err(|e| e.to_string())?;
                Ok(Event::Saved(doc.id))
            }
            Effect::Drop(id) => {
                match fs::remove_file(self.path(id)) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err.to_string()),
                }
                Ok(Event::Dropped(id))
            }
        }
    }
}

/// shroom was called smash: the old data dir (sessions, settings, images,
/// checkpoints) moves to the new name on first start, unless there is
/// already data under it. Returns `dir`.
/// ponytail: drop once no install predates the rename (2026-10).
fn adopt(old: &Path, dir: &Path) -> PathBuf {
    if !dir.exists() && old.is_dir() && fs::rename(old, dir).is_err() {
        eprintln!(
            "shroom: could not move {} to {}",
            old.display(),
            dir.display()
        );
    }
    dir.to_path_buf()
}

impl Backend for Files {
    fn exec(&mut self, effect: Effect) -> Vec<Event> {
        match self.exec_inner(effect) {
            Ok(event) => vec![event],
            Err(err) => vec![Event::Failed(err)],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_old_data_dir_moves_once() {
        let base = std::env::temp_dir().join(format!("shroom-adopt-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (old, dir) = (base.join("smash"), base.join("shroom"));
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("1.json"), "kept").unwrap();
        assert_eq!(adopt(&old, &dir), dir);
        assert_eq!(fs::read_to_string(dir.join("1.json")).unwrap(), "kept");
        assert!(!old.exists());
        // Data under the new name wins; a stray old dir is left alone.
        fs::create_dir_all(&old).unwrap();
        adopt(&old, &dir);
        assert!(old.exists() && dir.join("1.json").exists());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn an_unchanged_save_touches_nothing() {
        let dir = std::env::temp_dir().join(format!("shroom-durable-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("1.json");
        write_durably(&path, b"one").unwrap();
        let before = fs::metadata(&path).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        write_durably(&path, b"one").unwrap();
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), before);
        write_durably(&path, b"two").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "two");
        assert!(!path.with_extension("json.part").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stray_files_never_hide_sessions() {
        let dir = std::env::temp_dir().join(format!("shroom-load-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("1.json"),
            r#"{"id":1,"title":"keep","body":"real chat"}"#,
        )
        .unwrap();
        fs::write(dir.join("models.json"), r#"{"deepseek":{"models":{}}}"#).unwrap();
        fs::write(dir.join("settings.json"), r#"{"model":"x"}"#).unwrap();
        fs::write(dir.join("2.json"), "{ torn").unwrap();
        let docs = Files::new(&dir).load().unwrap();
        assert_eq!(docs.len(), 1, "other json files and a torn doc are skipped");
        assert_eq!(docs[0].body, "real chat");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn saves_loads_and_drops_through_the_backend_trait() {
        let dir = std::env::temp_dir().join(format!("shroom-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut backend = Files::new(&dir);

        let doc = Doc {
            id: 3,
            title: "three".into(),
            body: String::new(),
        };
        assert!(matches!(
            backend.exec(Effect::Save(doc.clone())).as_slice(),
            [Event::Saved(3)]
        ));
        assert!(
            matches!(backend.exec(Effect::Load).as_slice(), [Event::Loaded(docs)] if docs == &vec![doc])
        );
        assert!(matches!(
            backend.exec(Effect::Drop(3)).as_slice(),
            [Event::Dropped(3)]
        ));
        assert!(
            matches!(backend.exec(Effect::Load).as_slice(), [Event::Loaded(docs)] if docs.is_empty())
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
