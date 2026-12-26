//! Lossless transcript log storage backed solely by `messages` and external-content `messages_fts`.
//!
//! Invariants:
//! - Every non-empty log line is stored verbatim in `messages.raw_json` with `is_log = 1`.
//!   Unparseable or future record kinds are never dropped: they are stored with
//!   `kind = 'unknown'`, `role = 'unknown'`, `text = ''`, `active = 0`.
//! - `Record::Rewrite` and `Record::Seed` keep their original verbatim wrapper line
//!   (`is_log = 1`, `active = 0`, `text = ''`). Prior rows are marked `active = 0`
//!   (which removes them from `messages_fts` via trigger), and the snapshot's inner
//!   records are inserted with `is_log = 0`, `active = 1`.
//! - Normal sessions (no `Rewrite`/`Seed`, no unknown lines) have `is_log = 1, active = 1`
//!   on every row: zero extra rows and zero duplicate storage.

use rusqlite::{Connection, Transaction, params};
use serde_json::Value;

use crate::transcript::{Block, Record, Stop};

use super::move_session::prune_session_tx;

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
    is_log: bool,
    active: bool,
}

fn stop_label(stop: Stop) -> &'static str {
    match stop {
        Stop::EndTurn => "end_turn",
        Stop::ToolUse => "tool_use",
        Stop::MaxTokens => "max_tokens",
        Stop::StopSequence => "stop_sequence",
        Stop::PauseTurn => "pause_turn",
        Stop::Refusal => "refusal",
        Stop::Other => "other",
    }
}

fn unknown_row(raw_json: String) -> IndexedRow {
    IndexedRow {
        role: "unknown",
        kind: "unknown",
        model: None,
        stop_reason: None,
        text: String::new(),
        input_tokens: None,
        output_tokens: None,
        cache_read: None,
        cache_write: None,
        tool_names: None,
        raw_json,
        is_log: true,
        active: false,
    }
}

fn push_record(
    record: &Record,
    raw_json: String,
    is_log: bool,
    deactivated_prior: &mut bool,
    out: &mut Vec<IndexedRow>,
) {
    match record {
        Record::Rewrite { records } | Record::Seed { records } => {
            // Deactivate every row before this snapshot (both previously
            // buffered rows in this batch and committed rows in the DB).
            *deactivated_prior = true;
            for prev in out.iter_mut() {
                prev.active = false;
            }
            if is_log {
                let kind = match record {
                    Record::Rewrite { .. } => "rewrite",
                    Record::Seed { .. } => "seed",
                    _ => unreachable!(),
                };
                out.push(IndexedRow {
                    role: "system",
                    kind,
                    model: None,
                    stop_reason: None,
                    text: String::new(),
                    input_tokens: None,
                    output_tokens: None,
                    cache_read: None,
                    cache_write: None,
                    tool_names: None,
                    raw_json,
                    is_log: true,
                    active: false,
                });
            }
            for inner in records {
                let inner_raw = serde_json::to_string(inner).unwrap_or_default();
                push_record(inner, inner_raw, false, deactivated_prior, out);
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
                is_log,
                active: true,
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
                is_log,
                active: true,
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
                is_log,
                active: true,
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
                is_log,
                active: true,
            });
        }
    }
}

fn index_log_lines<'a>(lines: impl IntoIterator<Item = &'a str>) -> (bool, Vec<IndexedRow>) {
    let mut rows = Vec::new();
    let mut deactivated_prior = false;
    for raw in lines {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<Record>(trimmed) {
            Ok(record) => {
                push_record(
                    &record,
                    trimmed.to_string(),
                    true,
                    &mut deactivated_prior,
                    &mut rows,
                );
            }
            Err(_) => rows.push(unknown_row(trimmed.to_string())),
        }
    }
    (deactivated_prior, rows)
}

fn insert_indexed_rows_tx(
    tx: &Transaction<'_>,
    project_id: &str,
    doc_i: i64,
    start_seq: i64,
    rows: &[IndexedRow],
) -> Result<(), String> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut insert_msg = tx
        .prepare_cached(
            "INSERT INTO messages (
                project_id, doc_id, seq, role, kind, model, stop_reason, text,
                input_tokens, output_tokens, cache_read, cache_write, tool_names,
                raw_json, is_log, active
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
        )
        .map_err(|e| e.to_string())?;
    for (offset, row) in rows.iter().enumerate() {
        let seq_i = start_seq + offset as i64;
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
                i64::from(row.is_log),
                i64::from(row.active),
            ])
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn insert_tail_lines_tx(
    tx: &Transaction<'_>,
    project_id: &str,
    doc_i: i64,
    start_seq: i64,
    tail: &[&str],
) -> Result<(), String> {
    let (deactivated_prior, rows) = index_log_lines(tail.iter().copied());
    if deactivated_prior {
        tx.execute(
            "UPDATE messages SET active = 0
             WHERE project_id = ?1 AND doc_id = ?2 AND active = 1",
            params![project_id, doc_i],
        )
        .map_err(|e| e.to_string())?;
    }
    insert_indexed_rows_tx(tx, project_id, doc_i, start_seq, &rows)
}

fn next_seq_tx(tx: &Transaction<'_>, project_id: &str, doc_i: i64) -> Result<i64, String> {
    tx.query_row(
        "SELECT COALESCE(MAX(seq) + 1, 0) FROM messages WHERE project_id = ?1 AND doc_id = ?2",
        params![project_id, doc_i],
        |r| r.get(0),
    )
    .map_err(|e| e.to_string())
}

fn recompute_active_prefix_tx(
    tx: &Transaction<'_>,
    project_id: &str,
    doc_i: i64,
) -> Result<(), String> {
    let last_snap: Option<i64> = tx
        .query_row(
            "SELECT MAX(seq) FROM messages
             WHERE project_id = ?1 AND doc_id = ?2 AND kind IN ('rewrite', 'seed')",
            params![project_id, doc_i],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    match last_snap {
        Some(snap_seq) => {
            tx.execute(
                "UPDATE messages SET active = 0
                 WHERE project_id = ?1 AND doc_id = ?2 AND seq <= ?3 AND active = 1",
                params![project_id, doc_i, snap_seq],
            )
            .map_err(|e| e.to_string())?;
            tx.execute(
                "UPDATE messages SET active = 1
                 WHERE project_id = ?1 AND doc_id = ?2 AND seq > ?3
                   AND kind NOT IN ('unknown', 'rewrite', 'seed') AND active = 0",
                params![project_id, doc_i, snap_seq],
            )
            .map_err(|e| e.to_string())?;
        }
        None => {
            tx.execute(
                "UPDATE messages SET active = 1
                 WHERE project_id = ?1 AND doc_id = ?2
                   AND kind NOT IN ('unknown', 'rewrite', 'seed') AND active = 0",
                params![project_id, doc_i],
            )
            .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// Reconstruct a session's canonical JSONL log verbatim from `messages.raw_json`.
pub fn read_log_from_conn(
    conn: &Connection,
    project_id: &str,
    doc_i: i64,
) -> Result<Option<String>, String> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT raw_json FROM messages
             WHERE project_id = ?1 AND doc_id = ?2 AND is_log = 1
             ORDER BY seq ASC",
        )
        .map_err(|e| e.to_string())?;
    let mut rows = stmt
        .query(params![project_id, doc_i])
        .map_err(|e| e.to_string())?;
    let mut out = String::new();
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let raw = row
            .get_ref(0)
            .map_err(|e| e.to_string())?
            .as_str()
            .map_err(|e| e.to_string())?;
        out.push_str(raw);
        out.push('\n');
    }
    Ok((!out.is_empty()).then_some(out))
}

/// Fast-path O(delta) append: inserts `lines` starting at `base_seq` only when
/// `COALESCE(MAX(seq) + 1, 0) == base_seq`. Zero prefix scan.
pub fn append_log_tx(
    tx: &Transaction<'_>,
    project_id: &str,
    doc_i: i64,
    base_seq: i64,
    lines: &[&str],
) -> Result<bool, String> {
    let next_seq = next_seq_tx(tx, project_id, doc_i)?;
    if next_seq != base_seq {
        return Ok(false);
    }
    let normalized: Vec<&str> = lines
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if normalized.is_empty() {
        return Ok(true);
    }
    insert_tail_lines_tx(tx, project_id, doc_i, next_seq, &normalized)?;
    Ok(true)
}

/// Sync `messages` with `lines` using a single-pass streaming prefix check over
/// verbatim `is_log = 1` rows.
pub fn write_log_lines_tx(
    tx: &Transaction<'_>,
    project_id: &str,
    doc_i: i64,
    lines: &[&str],
) -> Result<(), String> {
    let mut iter = lines.iter().map(|s| s.trim()).filter(|s| !s.is_empty());
    let first = iter.next();
    let Some(first) = first else {
        delete_messages_tx(tx, project_id, doc_i)?;
        prune_session_tx(tx, project_id, doc_i)?;
        return Ok(());
    };
    let mut incoming = std::iter::once(first).chain(iter);

    let mut cut_seq: Option<i64> = None;
    let mut tail_lines: Vec<&str> = Vec::new();
    {
        let mut stmt = tx
            .prepare_cached(
                "SELECT seq, raw_json FROM messages
                 WHERE project_id = ?1 AND doc_id = ?2 AND is_log = 1
                 ORDER BY seq ASC",
            )
            .map_err(|e| e.to_string())?;
        let mut cursor = stmt
            .query(params![project_id, doc_i])
            .map_err(|e| e.to_string())?;

        loop {
            match (cursor.next().map_err(|e| e.to_string())?, incoming.next()) {
                (Some(row), Some(line)) => {
                    let seq: i64 = row.get(0).map_err(|e| e.to_string())?;
                    let raw = row
                        .get_ref(1)
                        .map_err(|e| e.to_string())?
                        .as_str()
                        .map_err(|e| e.to_string())?;
                    if raw != line {
                        cut_seq = Some(seq);
                        tail_lines.push(line);
                        tail_lines.extend(incoming);
                        break;
                    }
                }
                (Some(row), None) => {
                    cut_seq = Some(row.get(0).map_err(|e| e.to_string())?);
                    break;
                }
                (None, Some(line)) => {
                    tail_lines.push(line);
                    tail_lines.extend(incoming);
                    break;
                }
                (None, None) => {
                    // Exact match: zero writes, zero deletes, zero JSON parses.
                    return Ok(());
                }
            }
        }
    }

    if let Some(cut) = cut_seq {
        let deleted_snapshot: bool = tx
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM messages
                    WHERE project_id = ?1 AND doc_id = ?2 AND seq >= ?3
                      AND kind IN ('rewrite', 'seed')
                )",
                params![project_id, doc_i, cut],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        tx.execute(
            "DELETE FROM messages WHERE project_id = ?1 AND doc_id = ?2 AND seq >= ?3",
            params![project_id, doc_i, cut],
        )
        .map_err(|e| e.to_string())?;
        if deleted_snapshot {
            recompute_active_prefix_tx(tx, project_id, doc_i)?;
        }
    }

    if tail_lines.is_empty() {
        return Ok(());
    }
    let start_seq = cut_seq.unwrap_or(next_seq_tx(tx, project_id, doc_i)?);
    insert_tail_lines_tx(tx, project_id, doc_i, start_seq, &tail_lines)
}

/// Convenience helper for raw JSONL blobs (legacy migration / tests).
pub fn write_log_str_tx(
    tx: &Transaction<'_>,
    project_id: &str,
    doc_i: i64,
    log: &str,
) -> Result<(), String> {
    let lines: Vec<&str> = log
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    write_log_lines_tx(tx, project_id, doc_i, &lines)
}

/// Remove every message for a session; external-content FTS5 delete triggers
/// clean up matching index entries automatically.
pub fn delete_messages_tx(
    tx: &Transaction<'_>,
    project_id: &str,
    doc_i: i64,
) -> Result<(), String> {
    tx.execute(
        "DELETE FROM messages WHERE project_id = ?1 AND doc_id = ?2",
        params![project_id, doc_i],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}
