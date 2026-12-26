//! SQLite connection setup, schema DDL, and versioned migrations (`PRAGMA user_version`).

use std::fs;
use std::path::Path;

use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};

use super::move_session::prune_session_tx;
use super::transcript_store;

pub const SCHEMA_VERSION: i32 = 3;
pub const MIGRATION_FLAG: &str = "migrated_disk_v1";

pub fn open_write_conn(path: &Path) -> Result<Connection, String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let conn = Connection::open(path).map_err(|e| e.to_string())?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA busy_timeout = 5000;
         PRAGMA foreign_keys = ON;
         PRAGMA cache_size = -64000;
         PRAGMA temp_store = MEMORY;
         PRAGMA mmap_size = 268435456;
         PRAGMA wal_autocheckpoint = 1000;",
    )
    .map_err(|e| e.to_string())?;
    Ok(conn)
}

pub fn open_read_conn(path: &Path) -> Result<Connection, String> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags).map_err(|e| e.to_string())?;
    conn.execute_batch(
        "PRAGMA busy_timeout = 5000;
         PRAGMA cache_size = -64000;
         PRAGMA temp_store = MEMORY;
         PRAGMA mmap_size = 268435456;",
    )
    .map_err(|e| e.to_string())?;
    Ok(conn)
}

fn user_version(conn: &Connection) -> Result<i32, String> {
    conn.query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(|e| e.to_string())
}

fn set_user_version(conn: &Connection, version: i32) -> Result<(), String> {
    conn.execute_batch(&format!("PRAGMA user_version = {version};"))
        .map_err(|e| e.to_string())
}

fn has_column(conn: &Connection, table: &str, col: &str) -> Result<bool, String> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(|e| e.to_string())?;
    let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let name: String = row.get(1).map_err(|e| e.to_string())?;
        if name == col {
            return Ok(true);
        }
    }
    Ok(false)
}

fn fts_needs_rebuild(conn: &Connection) -> Result<bool, String> {
    let existing_sql: Option<String> = match conn.query_row(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'messages_fts'",
        [],
        |r| r.get(0),
    ) {
        Ok(sql) => Some(sql),
        Err(rusqlite::Error::QueryReturnedNoRows) => None,
        Err(err) => return Err(err.to_string()),
    };
    let Some(sql) = existing_sql else {
        return Ok(false);
    };
    let norm: String = sql.chars().filter(|c| !c.is_whitespace()).collect();
    Ok(!norm.contains("content='messages'"))
}

fn create_fts_and_triggers(conn: &Connection, rebuild: bool) -> Result<(), String> {
    if rebuild {
        conn.execute_batch(
            "DROP TRIGGER IF EXISTS messages_ai;
             DROP TRIGGER IF EXISTS messages_ad;
             DROP TRIGGER IF EXISTS messages_au_del;
             DROP TRIGGER IF EXISTS messages_au_ins;
             DROP TABLE IF EXISTS messages_fts;",
        )
        .map_err(|e| e.to_string())?;
    }
    conn.execute_batch(
        "CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
            text,
            project_id UNINDEXED,
            doc_id UNINDEXED,
            seq UNINDEXED,
            role UNINDEXED,
            content = 'messages',
            content_rowid = 'rowid',
            tokenize = 'porter unicode61'
        );

        CREATE TRIGGER IF NOT EXISTS messages_ai AFTER INSERT ON messages
        WHEN new.active = 1 AND new.text != '' BEGIN
            INSERT INTO messages_fts(rowid, text, project_id, doc_id, seq, role)
            VALUES (new.rowid, new.text, new.project_id, new.doc_id, new.seq, new.role);
        END;

        CREATE TRIGGER IF NOT EXISTS messages_ad AFTER DELETE ON messages
        WHEN old.active = 1 AND old.text != '' BEGIN
            INSERT INTO messages_fts(messages_fts, rowid, text, project_id, doc_id, seq, role)
            VALUES ('delete', old.rowid, old.text, old.project_id, old.doc_id, old.seq, old.role);
        END;

        CREATE TRIGGER IF NOT EXISTS messages_au_del AFTER UPDATE OF active, text ON messages
        WHEN old.active = 1 AND old.text != '' BEGIN
            INSERT INTO messages_fts(messages_fts, rowid, text, project_id, doc_id, seq, role)
            VALUES ('delete', old.rowid, old.text, old.project_id, old.doc_id, old.seq, old.role);
        END;

        CREATE TRIGGER IF NOT EXISTS messages_au_ins AFTER UPDATE OF active, text ON messages
        WHEN new.active = 1 AND new.text != '' BEGIN
            INSERT INTO messages_fts(rowid, text, project_id, doc_id, seq, role)
            VALUES (new.rowid, new.text, new.project_id, new.doc_id, new.seq, new.role);
        END;",
    )
    .map_err(|e| e.to_string())?;
    if rebuild {
        conn.execute_batch("INSERT INTO messages_fts(messages_fts) VALUES('rebuild');")
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub fn init_schema(conn: &mut Connection) -> Result<(), String> {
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
            is_log        INTEGER NOT NULL DEFAULT 1,
            active        INTEGER NOT NULL DEFAULT 1,
            PRIMARY KEY (project_id, doc_id, seq)
        );
        CREATE INDEX IF NOT EXISTS idx_messages_role
            ON messages(project_id, doc_id, role);
        CREATE INDEX IF NOT EXISTS idx_messages_model
            ON messages(model);

        CREATE TABLE IF NOT EXISTS meta (
            key   TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );",
    )
    .map_err(|e| e.to_string())?;

    let version = user_version(conn)?;
    if version >= SCHEMA_VERSION {
        return Ok(());
    }

    // Upgrade pre-v3 messages table with is_log/active columns before creating
    // triggers that reference them.
    let mut columns_added = false;
    if !has_column(conn, "messages", "is_log")? {
        conn.execute_batch("ALTER TABLE messages ADD COLUMN is_log INTEGER NOT NULL DEFAULT 1;")
            .map_err(|e| e.to_string())?;
        columns_added = true;
    }
    if !has_column(conn, "messages", "active")? {
        conn.execute_batch("ALTER TABLE messages ADD COLUMN active INTEGER NOT NULL DEFAULT 1;")
            .map_err(|e| e.to_string())?;
        columns_added = true;
    }

    let rebuild_fts = if version < 2 {
        fts_needs_rebuild(conn)? || columns_added
    } else {
        columns_added
    };
    create_fts_and_triggers(conn, rebuild_fts)?;

    if version < 3 {
        // Ensure triggers match the v3 active/is_log definition even when
        // upgrading from a v2 database that already had external-content FTS5.
        conn.execute_batch(
            "DROP TRIGGER IF EXISTS messages_ai;
             DROP TRIGGER IF EXISTS messages_ad;
             DROP TRIGGER IF EXISTS messages_au_del;
             DROP TRIGGER IF EXISTS messages_au_ins;",
        )
        .map_err(|e| e.to_string())?;
        create_fts_and_triggers(conn, false)?;
        migrate_legacy_log_slots(conn)?;
    }

    set_user_version(conn, SCHEMA_VERSION)?;
    Ok(())
}

/// Move any legacy `slots.slot = 'log'` blobs into `messages` one session at a
/// time (bounded memory) and remove the duplicate rows from `slots`.
fn migrate_legacy_log_slots(conn: &mut Connection) -> Result<(), String> {
    let keys: Vec<(String, i64)> = {
        let mut stmt = conn
            .prepare("SELECT project_id, doc_id FROM slots WHERE slot = 'log' ORDER BY project_id, doc_id")
            .map_err(|e| e.to_string())?;
        let iter = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for row in iter {
            out.push(row.map_err(|e| e.to_string())?);
        }
        out
    };

    for (project_id, doc_i) in keys {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let value: Option<String> = match tx.query_row(
            "SELECT value FROM slots WHERE project_id = ?1 AND doc_id = ?2 AND slot = 'log'",
            params![&project_id, doc_i],
            |r| r.get(0),
        ) {
            Ok(v) => Some(v),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(err) => return Err(err.to_string()),
        };
        if let Some(value) = value {
            let indexed: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM messages WHERE project_id = ?1 AND doc_id = ?2)",
                    params![&project_id, doc_i],
                    |r| r.get(0),
                )
                .map_err(|e| e.to_string())?;
            if !indexed {
                transcript_store::write_log_str_tx(&tx, &project_id, doc_i, &value)?;
            }
            tx.execute(
                "DELETE FROM slots WHERE project_id = ?1 AND doc_id = ?2 AND slot = 'log'",
                params![&project_id, doc_i],
            )
            .map_err(|e| e.to_string())?;
            prune_session_tx(&tx, &project_id, doc_i)?;
        }
        tx.commit().map_err(|e| e.to_string())?;
    }
    Ok(())
}
