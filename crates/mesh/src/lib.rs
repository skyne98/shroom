//! Sessions on the mesh: a conversation log on a mycelium Stream, so a
//! session one app writes is read by another — and followed live.
//!
//! Entries are the same JSON lines the local log holds, one record each: a
//! mycelium stream carries bytes it can encode itself, and a record holds
//! serde_json::Values (a tool call's input), which its bincode encoding
//! cannot decode back. JSON entries also mean the log reads the same in a
//! file, on the wire and in a stream.

use mycelium::{Mycelium, Node, Running, Stream};
use shroom_backend::transcript::Record;

/// The tag a log's entries carry. A stream's default is the name of the Rust
/// type that wrote it, so two apps with two types would never see each
/// other's entries: both name this one, which is `mycelium-agents`'
/// (`LOG_TYPE_TAG` in its runner) — the app whose sessions these are.
pub const LOG_TAG: &str = "mycelium_agents::log";

pub struct Mesh {
    db: Mycelium,
}

impl Mesh {
    pub fn at(db: Mycelium) -> Self {
        Self { db }
    }

    /// The node under the mesh, for the streams beside the log (a draft, a
    /// live channel) that the session layout also names.
    pub fn db(&self) -> &Mycelium {
        &self.db
    }

    /// A node in this process, its log under dir. Keep the Running alive:
    /// dropping it stops the node. Another app reaches it at addr.
    pub async fn serve(
        addr: std::net::SocketAddr,
        dir: impl Into<std::path::PathBuf>,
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

    fn log(&self, session: &str) -> Stream<String> {
        self.db
            .stream::<String>(&log_name(session))
            .type_tag(LOG_TAG)
    }

    /// Append records: returns once a majority holds them on disk.
    pub async fn append(&self, session: &str, records: &[Record]) -> Result<Vec<u64>, String> {
        let lines = records
            .iter()
            .map(|record| serde_json::to_string(record).map_err(|err| err.to_string()))
            .collect::<Result<Vec<_>, _>>()?;
        self.log(session)
            .append_many(&lines)
            .await
            .map_err(|err| err.to_string())
    }

    /// The session's whole log.
    pub async fn read(&self, session: &str) -> Result<Vec<Record>, String> {
        let log = self.log(session);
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
        session: &str,
        from: u64,
    ) -> Result<tokio::sync::mpsc::Receiver<(u64, Record)>, String> {
        let mut lines = self
            .log(session)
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

pub fn log_name(session: &str) -> String {
    format!("session/{session}/log")
}
