//! Append-only session log: one JSON line per action or event.
//!
//! The log *is* the session state: the UI is a fold over it, replay is reading
//! it back, and a crash leaves at most one torn trailing line. Parsing uses
//! sonic-rs; at session scale the win comes from deserializing borrowed where
//! possible (see `crates/ext/examples/json-bench.rs`).

use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use shroom_core::{Action, Event};

mod queue;

pub use queue::FileQueue;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Record {
    /// Monotonic per session, starting at 0.
    pub seq: u64,
    /// Unix milliseconds.
    pub ts_ms: u64,
    #[serde(flatten)]
    pub body: Body,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data")]
pub enum Body {
    Action(Action),
    Event(Event),
}

/// Open handle. Writes are append-only; a session file is never rewritten.
/// Records are written on the file queue's thread, never on the UI thread.
pub struct Session {
    path: PathBuf,
    seq: u64,
    queue: FileQueue,
    writer: Arc<Mutex<BufWriter<File>>>,
}

impl Session {
    /// Creates `dir` and a new `<unix_ms>-<pid>.jsonl` file inside it.
    pub fn create(dir: impl AsRef<Path>) -> io::Result<Self> {
        Self::create_with(dir, FileQueue::spawn())
    }

    /// [`Session::create`] with its appends going through `queue`: a caller
    /// with a file queue of its own (the UI) shares it, so one flush lands
    /// both the log and the other queued files.
    pub fn create_with(dir: impl AsRef<Path>, queue: FileQueue) -> io::Result<Self> {
        let dir = dir.as_ref();
        std::fs::create_dir_all(dir)?;
        let id = format!("{}-{}", now_ms(), std::process::id());
        let path = dir.join(format!("{id}.jsonl"));
        Self::open_with(path, queue)
    }

    /// Opens an existing log and continues its sequence.
    pub fn open(path: impl Into<PathBuf>) -> io::Result<Self> {
        Self::open_with(path, FileQueue::spawn())
    }

    fn open_with(path: impl Into<PathBuf>, queue: FileQueue) -> io::Result<Self> {
        let path = path.into();
        // A brand-new log does not exist yet; that is not an error.
        let next = match read(&path) {
            Ok(records) => records.last().map(|record| record.seq + 1).unwrap_or(0),
            Err(err) if err.kind() == io::ErrorKind::NotFound => 0,
            Err(err) => return Err(err),
        };
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        Ok(Self {
            path,
            seq: next,
            queue,
            writer: Arc::new(Mutex::new(BufWriter::new(file))),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// Queues one record on the file queue. The write happens in order on
    /// the queue's thread; [`Session::flush`] waits for it (a crash loses at
    /// most what is still queued since the last flush).
    pub fn append(&mut self, body: Body) -> io::Result<u64> {
        let seq = self.seq;
        let record = Record {
            seq,
            ts_ms: now_ms(),
            body,
        };
        let mut line = sonic_rs::to_vec(&record).map_err(io::Error::other)?;
        line.push(b'\n');
        let writer = self.writer.clone();
        self.queue.work(move || {
            let mut writer = writer.lock().unwrap_or_else(|err| err.into_inner());
            let _ = writer.write_all(&line);
            let _ = writer.flush();
        });
        self.seq += 1;
        Ok(seq)
    }

    /// Waits until everything queued before this call has been written.
    pub fn flush(&self) {
        self.queue.flush();
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.flush();
    }
}

/// Reads every complete record. A torn trailing line (crash mid-write) is
/// skipped rather than failing the whole replay.
pub fn read(path: impl AsRef<Path>) -> io::Result<Vec<Record>> {
    let bytes = std::fs::read(path)?;
    let mut records = Vec::new();
    for line in bytes.split(|byte| *byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        if let Ok(record) = sonic_rs::from_slice::<Record>(line) {
            records.push(record);
        }
    }
    Ok(records)
}

/// Every action and every event lands in the log; `view` is not recorded
/// (a view is derivable state, and it changes every frame).
impl shroom_core::Hooks for Session {
    fn action(&mut self, action: Action) -> Option<Action> {
        // Hooks cannot fail: a full disk must not take the UI down with it.
        let _ = self.append(Body::Action(action.clone()));
        Some(action)
    }

    fn event(&mut self, event: &Event) {
        let _ = self.append(Body::Event(event.clone()));
    }

    fn flush(&mut self) {
        Session::flush(self);
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir() -> PathBuf {
        // Tests run in parallel: pid + millisecond alone can collide.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "shroom-session-{}-{}-{}",
            std::process::id(),
            now_ms(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn appends_replays_and_survives_a_torn_tail() {
        let dir = temp_dir();
        let mut session = Session::create(&dir).unwrap();

        assert_eq!(session.append(Body::Action(Action::New)).unwrap(), 0);
        assert_eq!(session.append(Body::Event(Event::Saved(1))).unwrap(), 1);
        assert_eq!(
            session
                .append(Body::Event(Event::Failed("boom".into())))
                .unwrap(),
            2
        );

        session.flush();
        let records = read(session.path()).unwrap();
        assert_eq!(records.len(), 3);
        assert_eq!(records[0].body, Body::Action(Action::New));
        assert_eq!(records[2].body, Body::Event(Event::Failed("boom".into())));

        // Reopening continues the sequence instead of restarting it.
        drop(session);
        let mut session = Session::open(session_path(&dir)).unwrap();
        assert_eq!(session.seq(), 3);
        assert_eq!(session.append(Body::Action(Action::Select(1))).unwrap(), 3);

        // A crash mid-write leaves a partial line; replay keeps the good ones.
        let path = session.path().to_path_buf();
        drop(session);
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"{\"seq\":9,\"ts_ms\":1,\"kind\":\"Act")
            .unwrap();
        drop(file);

        let records = read(&path).unwrap();
        assert_eq!(records.len(), 4, "torn tail skipped");
        assert_eq!(
            records.iter().map(|r| r.seq).collect::<Vec<_>>(),
            vec![0, 1, 2, 3]
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn client_writes_actions_and_events_into_the_log() {
        let dir = temp_dir();
        let session = Session::create(dir.join("sessions")).unwrap();
        let path = session.path().to_path_buf();

        let mut client = shroom_client::Client::with_hooks(
            shroom_backend::Files::new(dir.join("data")),
            Box::new(session),
        );
        client.start();
        client.dispatch(Action::New);
        // Saves land on the writer thread now: flush waits for the
        // write and folds its Saved event into the log.
        client.flush();

        let records = read(&path).unwrap();
        assert!(matches!(records[0].body, Body::Event(Event::Loaded(_))));
        assert!(
            records
                .iter()
                .any(|r| matches!(r.body, Body::Action(Action::New)))
        );
        assert!(
            records
                .iter()
                .any(|r| matches!(r.body, Body::Event(Event::Saved(1))))
        );
        assert_eq!(
            records.iter().map(|r| r.seq).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn session_path(dir: &Path) -> PathBuf {
        std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .next()
            .unwrap()
            .path()
    }
}
