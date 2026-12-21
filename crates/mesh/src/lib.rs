//! Sessions on the mesh: a conversation log and its rendered transcript as
//! mycelium streams, so a session one app writes is read — and followed live
//! — by another.
//!
//! Entries are the same JSON the local files hold, one per entry: a
//! mycelium stream carries bytes it can encode itself, and a record holds
//! serde_json::Values (a tool call's input), which its bincode encoding
//! cannot decode back. JSON entries also mean the log reads the same in a
//! file, on the wire and in a stream.

use std::path::PathBuf;

use mycelium::{Mycelium, Node, Running, Stream};
use shroom_backend::transcript::Record;

pub mod store;
mod sync;

pub use store::{AppStore, Local, Merge, SessionStore, migrate_project};
pub use sync::{Ask, Heard, Link, LinkSender, View, Where};

/// Shared CRDT map holding real-time per-session metadata (`SessionMeta`).
pub const SESSIONS_MAP: &str = "shroom.sessions";

/// Lightweight real-time session metadata synced eagerly across the mesh so
/// remote clients (like Vibro) see active/running sessions immediately without
/// replaying every historical transcript or log stream.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SessionMeta {
    pub title: String,
    pub project: String,
    #[serde(default)]
    pub updated_ms: u64,
    #[serde(default)]
    pub running: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// The tag a log's entries carry. A stream's default is the name of the Rust
/// type that wrote it, so two apps with two types would never see each
/// other's entries: both name this one, which is `mycelium-agents`'
/// (`LOG_TYPE_TAG` in its runner) — the app whose sessions these are.
pub const LOG_TAG: &str = "mycelium_agents::log";

/// The tag the rendered transcript's entries carry.
pub const VIEW_TAG: &str = "shroom.view";

/// The stream of sessions that exist, announced once each.
pub const SESSIONS: &str = "sessions";
pub const SESSIONS_TAG: &str = "shroom.sessions";

/// The tag a session's remote turn-command stream carries (prompt/abort
/// requests directed to the device that owns the session).
pub const CMD_TAG: &str = "shroom.cmd";

/// One remote turn command directed to a session's owning device.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum TurnCommand {
    /// Run a user prompt on the session's owning device.
    Prompt {
        id: String,
        text: String,
        model: Option<String>,
        effort: Option<String>,
        from: String,
    },
    /// Cancel the currently running turn on the session's owning device.
    Abort { from: String },
}

/// The owning device prefix of a session key (`<device>.<project>.<doc>`).
pub fn session_owner(key: &str) -> Option<&str> {
    key.split('.').next().filter(|s| !s.is_empty())
}

/// A session's name on the mesh: the device that made it, and the document
/// id it has there. Document ids are small per-device numbers, so the pair
/// is what makes a session unique between two apps.
pub fn key(device: &str, doc: u64) -> String {
    format!("{device}.{doc}")
}

/// A session's name on the mesh when project is part of it: document ids are
/// per project, so the same device can have a `1` in two projects at once.
pub fn key_in(device: &str, project: &str, doc: u64) -> String {
    let project: String = project
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    format!("{device}.{project}.{doc}")
}

pub fn log_name(key: &str) -> String {
    format!("session/{key}/log")
}

pub fn view_name(key: &str) -> String {
    format!("session/{key}/view")
}

pub fn cmd_name(key: &str) -> String {
    format!("session/{key}/cmd")
}

/// This device's name on the mesh, made once and kept in the local
/// Mycelium node under `dir`: 16 hex digits, so two devices never claim the
/// same session key.
pub fn device(dir: impl Into<PathBuf>) -> String {
    let dir = dir.into();
    if let Ok(local) = Local::open(dir.join("mycelium")) {
        return local.device();
    }
    random_hex()
}

pub(crate) fn random_hex() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(0);
    let pid = std::process::id() as u64;
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!(
        "{:016x}",
        nanos.rotate_left(17)
            ^ pid.wrapping_mul(0x9e37_79b9_7f4a_7c15)
            ^ seq.wrapping_mul(0xbf58_476d_1ce4_e5b9)
    )
}

/// A session's announcement: what another app needs to list it.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Announce {
    pub key: String,
    pub title: String,
    /// The project directory the sender keeps the session in. Informational:
    /// another device opens a discovered session in its own current project.
    pub project: String,
}

#[derive(Clone)]
pub struct Mesh {
    db: Mycelium,
}

impl Mesh {
    pub fn at(db: Mycelium) -> Self {
        Self { db }
    }

    /// A node in this process, its log under `dir`. Keep the `Running` alive:
    /// dropping it stops the node. Another app reaches it at `addr`.
    pub async fn serve(
        addr: std::net::SocketAddr,
        dir: impl Into<PathBuf>,
    ) -> Result<(Running, Self), String> {
        let running = Node::bind(addr)
            .with_data_dir(dir)
            .start()
            .await
            .map_err(|err| err.to_string())?;
        let mesh = Self::at(running.handle());
        Ok((running, mesh))
    }

    /// Another app's node.
    pub async fn connect(addr: std::net::SocketAddr) -> Result<Self, String> {
        let db = Mycelium::join(addr).await.map_err(|err| err.to_string())?;
        Ok(Self::at(db))
    }

    /// Connect to any of `peers` using a shared cluster secret (for example
    /// derived from `mycelium::tailnet_secret`).
    pub async fn connect_secret(
        peers: Vec<mycelium::Peer>,
        secret: impl Into<String>,
    ) -> Result<Self, String> {
        let db = mycelium::Client::any(peers)
            .with_secret(secret)
            .connect()
            .await
            .map_err(|err| err.to_string())?;
        Ok(Self::at(db))
    }

    /// The node under the mesh, for the docs and channels beside the log.
    pub fn db(&self) -> &Mycelium {
        &self.db
    }

    pub(crate) fn log(&self, key: &str) -> Stream<String> {
        self.db.stream::<String>(&log_name(key)).type_tag(LOG_TAG)
    }

    pub(crate) fn view(&self, key: &str) -> Stream<String> {
        self.db.stream::<String>(&view_name(key)).type_tag(VIEW_TAG)
    }

    pub(crate) fn cmd(&self, key: &str) -> Stream<String> {
        self.db.stream::<String>(&cmd_name(key)).type_tag(CMD_TAG)
    }

    pub(crate) fn sessions(&self) -> Stream<String> {
        self.db.stream::<String>(SESSIONS).type_tag(SESSIONS_TAG)
    }

    /// Append records: returns once a majority holds them on disk.
    pub async fn append(&self, key: &str, records: &[Record]) -> Result<Vec<u64>, String> {
        let lines = records.iter().map(to_line).collect::<Result<Vec<_>, _>>()?;
        self.log(key)
            .append_many(&lines)
            .await
            .map_err(|err| err.to_string())
    }

    pub(crate) async fn append_view(&self, key: &str, op: &View) -> Result<u64, String> {
        let line = serde_json::to_string(op).map_err(|err| err.to_string())?;
        self.view(key)
            .append(&line)
            .await
            .map_err(|err| err.to_string())
    }

    pub(crate) async fn append_cmd(&self, key: &str, cmd: &TurnCommand) -> Result<u64, String> {
        let line = serde_json::to_string(cmd).map_err(|err| err.to_string())?;
        self.cmd(key)
            .append(&line)
            .await
            .map_err(|err| err.to_string())
    }

    pub(crate) async fn announce(&self, announce: &Announce) -> Result<u64, String> {
        let line = serde_json::to_string(announce).map_err(|err| err.to_string())?;
        self.sessions()
            .append(&line)
            .await
            .map_err(|err| err.to_string())
    }

    /// The session's whole log.
    pub async fn read(&self, key: &str) -> Result<Vec<Record>, String> {
        let log = self.log(key);
        // Linearizable: every append acknowledged before this call counts.
        let len = log.len().await.map_err(|err| err.to_string())?;
        let mut lines = log.watch(0).await.map_err(|err| err.to_string())?;
        let mut records = Vec::new();
        let mut seen = 0;
        while seen < len {
            match lines.recv().await {
                Some((_, line)) => {
                    seen += 1;
                    // A line this build cannot read (another app's kind, a
                    // newer format) is skipped, not fatal.
                    if let Ok(record) = serde_json::from_str(&line) {
                        records.push(record);
                    }
                }
                None => break,
            }
        }
        Ok(records)
    }

    /// Every record from the given index on, then new ones as they commit.
    pub async fn watch(
        &self,
        key: &str,
        from: u64,
    ) -> Result<tokio::sync::mpsc::Receiver<(u64, Record)>, String> {
        let mut lines = self
            .log(key)
            .watch(from)
            .await
            .map_err(|err| err.to_string())?;
        let (tx, rx) = tokio::sync::mpsc::channel(256);
        tokio::spawn(async move {
            while let Some((at, line)) = lines.recv().await {
                if let Ok(record) = serde_json::from_str::<Record>(&line)
                    && tx.send((at, record)).await.is_err()
                {
                    break;
                }
            }
        });
        Ok(rx)
    }
}

/// One record as the line the log holds.
pub fn to_line(record: &Record) -> Result<String, String> {
    serde_json::to_string(record).map_err(|err| err.to_string())
}
