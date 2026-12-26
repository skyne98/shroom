//! Atomic cross-project session moves and shared session pruning.

use rusqlite::{Connection, Transaction, TransactionBehavior, params};
use serde_json::{Value, json};
use shroom_core::DocId;

use super::now_ms;

/// Delete an empty `sessions` metadata row when neither `slots` nor `messages`
/// still reference it and `used_ms` is unset.
pub fn prune_session_tx(tx: &Transaction<'_>, project_id: &str, doc_i: i64) -> Result<(), String> {
    tx.execute(
        "DELETE FROM sessions
         WHERE project_id = ?1 AND doc_id = ?2
           AND used_ms IS NULL
           AND NOT EXISTS (SELECT 1 FROM slots WHERE project_id = ?1 AND doc_id = ?2)
           AND NOT EXISTS (SELECT 1 FROM messages WHERE project_id = ?1 AND doc_id = ?2)",
        params![project_id, doc_i],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn rewrite_doc_id(text: &str, id: DocId) -> String {
    match serde_json::from_str::<Value>(text) {
        Ok(mut value) => {
            value["id"] = json!(id);
            serde_json::to_string(&value).unwrap_or_else(|_| text.to_string())
        }
        Err(_) => text.to_string(),
    }
}

pub fn doc_title(text: &str) -> String {
    serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|v| v.get("title").and_then(Value::as_str).map(String::from))
        .unwrap_or_default()
}

pub fn move_session_tx(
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
                    "SELECT EXISTS(SELECT 1 FROM slots WHERE project_id = ?1 AND doc_id = ?2)
                         OR EXISTS(SELECT 1 FROM messages WHERE project_id = ?1 AND doc_id = ?2)",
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

    let rows: Vec<(String, String)> = {
        let mut stmt = tx
            .prepare("SELECT slot, value FROM slots WHERE project_id = ?1 AND doc_id = ?2")
            .map_err(|e| e.to_string())?;
        let iter = stmt
            .query_map(params![from_id, from_i], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for row in iter {
            out.push(row.map_err(|e| e.to_string())?);
        }
        out
    };

    let mut title = String::new();
    for (slot, value) in rows {
        if slot == "log" {
            continue;
        }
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

    let used_ms: Option<i64> = match tx.query_row(
        "SELECT used_ms FROM sessions WHERE project_id = ?1 AND doc_id = ?2",
        params![from_id, from_i],
        |r| r.get(0),
    ) {
        Ok(v) => v,
        Err(rusqlite::Error::QueryReturnedNoRows) => None,
        Err(err) => return Err(err.to_string()),
    };
    if title.is_empty() {
        title = match tx.query_row(
            "SELECT title FROM sessions WHERE project_id = ?1 AND doc_id = ?2",
            params![from_id, from_i],
            |r| r.get(0),
        ) {
            Ok(v) => v,
            Err(rusqlite::Error::QueryReturnedNoRows) => String::new(),
            Err(err) => return Err(err.to_string()),
        };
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

    // Move messages in place so rowids stay unchanged (messages_fts reads
    // UNINDEXED project_id/doc_id columns from messages by rowid).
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
