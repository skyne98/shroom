//! One-time import of the previous file-per-key store under `<store>/app/` and
//! `<store>/projects/`. Leaves the legacy directories intact.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, TransactionBehavior, params};
use shroom_core::DocId;

use super::now_ms;
use super::schema::MIGRATION_FLAG;
use super::transcript_store;
use super::writer::write_slot_tx;

pub fn migrate_legacy_disk(conn: &mut Connection, store_dir: &Path) -> Result<(), String> {
    let done: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM meta WHERE key = ?1)",
            params![MIGRATION_FLAG],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    if done {
        return Ok(());
    }

    let app_dir = store_dir.join("app");
    let projects_dir = store_dir.join("projects");
    if !app_dir.exists() && !projects_dir.exists() {
        conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
            params![MIGRATION_FLAG, now_ms().to_string()],
        )
        .map_err(|e| e.to_string())?;
        return Ok(());
    }

    let ts = now_ms();
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;

    if app_dir.exists() {
        let mut files = Vec::new();
        walk_files(&app_dir, &app_dir, &mut files)?;
        for (key, path) in files {
            let exists: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM app_kv WHERE key = ?1)",
                    params![&key],
                    |r| r.get(0),
                )
                .map_err(|e| e.to_string())?;
            if exists {
                continue;
            }
            if let Ok(bytes) = fs::read(&path) {
                tx.execute(
                    "INSERT INTO app_kv (key, value, updated_at) VALUES (?1, ?2, ?3)",
                    params![&key, bytes, ts],
                )
                .map_err(|e| e.to_string())?;
            }
        }
    }

    if projects_dir.exists()
        && let Ok(entries) = fs::read_dir(&projects_dir)
    {
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            let Some(project_id) = dir.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            tx.execute(
                "INSERT OR IGNORE INTO projects (id, path) VALUES (?1, ?2)",
                params![project_id, project_id],
            )
            .map_err(|e| e.to_string())?;

            let Ok(files) = fs::read_dir(&dir) else {
                continue;
            };
            for file in files.flatten() {
                let path = file.path();
                if !path.is_file() {
                    continue;
                }
                let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                let Ok(doc_id) = stem.parse::<DocId>() else {
                    continue;
                };
                let Some(ext) = path.extension().and_then(|s| s.to_str()) else {
                    continue;
                };
                let doc_i = doc_id as i64;
                if ext == "used" {
                    if let Ok(text) = fs::read_to_string(&path)
                        && let Ok(ms) = text.trim().parse::<u64>()
                    {
                        tx.execute(
                            "INSERT INTO sessions (project_id, doc_id, title, used_ms, updated_at)
                             VALUES (?1, ?2, '', ?3, ?4)
                             ON CONFLICT(project_id, doc_id) DO UPDATE SET
                               used_ms = COALESCE(sessions.used_ms, excluded.used_ms)",
                            params![project_id, doc_i, ms as i64, ts],
                        )
                        .map_err(|e| e.to_string())?;
                    }
                    continue;
                }
                if !matches!(ext, "doc" | "log" | "live" | "model" | "shared") {
                    continue;
                }
                let exists: bool = if ext == "log" {
                    tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM messages WHERE project_id = ?1 AND doc_id = ?2)",
                        params![project_id, doc_i],
                        |r| r.get(0),
                    )
                    .map_err(|e| e.to_string())?
                } else {
                    tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM slots WHERE project_id = ?1 AND doc_id = ?2 AND slot = ?3)",
                        params![project_id, doc_i, ext],
                        |r| r.get(0),
                    )
                    .map_err(|e| e.to_string())?
                };
                if exists {
                    continue;
                }
                if let Ok(text) = fs::read_to_string(&path) {
                    if ext == "log" {
                        transcript_store::write_log_str_tx(&tx, project_id, doc_i, &text)?;
                    } else {
                        write_slot_tx(&tx, project_id, doc_i, ext, &text, ts)?;
                    }
                }
            }
        }
    }

    tx.execute(
        "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
        params![MIGRATION_FLAG, ts.to_string()],
    )
    .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(())
}

fn decode_segment(seg: &str) -> String {
    let bytes = seg.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (from_hex(bytes[i + 1]), from_hex(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn from_hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn walk_files(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) -> Result<(), String> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.to_string()),
    };
    let mut seen = HashSet::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            walk_files(root, &path, out)?;
        } else if path.is_file()
            && let Ok(rel) = path.strip_prefix(root)
        {
            let parts: Vec<String> = rel
                .components()
                .filter_map(|c| c.as_os_str().to_str().map(decode_segment))
                .collect();
            if !parts.is_empty() {
                let key = parts.join("/");
                if seen.insert(key.clone()) {
                    out.push((key, path));
                }
            }
        }
    }
    Ok(())
}
