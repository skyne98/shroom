//! Read-only SQLite query tool (`sessions.sql` / `sessions.schema`) exposed to models.

use std::time::{Duration, Instant};

use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::types::{Value as SqlValue, ValueRef};
use serde::Serialize;
use serde_json::{Value, json};
use shroom_core::DocId;

use super::LocalStore;
use super::schema::open_read_conn;

const DEFAULT_SQL_LIMIT: usize = 200;
const MAX_SQL_LIMIT: usize = 1_000;
const SQL_TIMEOUT: Duration = Duration::from_secs(5);
const PREVIEW_CHARS: usize = 120;

/// Schema summary and query guide returned by `sessions.schema()` and injected
/// into the model's system prompt.
pub const SQL_DOCS: &str = r#"Session SQL (read-only SQLite + FTS5 over your sessions; secrets/app_kv are blocked):
sessions.sql(query, paramsOrOpts?) -> { columns, rows, row_count, truncated }
  paramsOrOpts: array of bound params, or { params?: [...], limit?: 1..1000 } (default limit 200)
sessions.schema() -> string  full schema and example queries

Tables:
  projects(id, path)
  sessions(project_id, doc_id, title, used_ms, updated_at)
  messages(project_id, doc_id, seq, role, kind, model, stop_reason, text,
           input_tokens, output_tokens, cache_read, cache_write, tool_names,
           raw_json, is_log, active)
  messages_fts(text, project_id, doc_id, seq, role)  -- FTS5 MATCH over active=1 rows
  slots(project_id, doc_id, slot, value, updated_at)  -- slot in ('doc','live','model','shared')
  (transcript logs live solely in messages.raw_json where is_log=1, ordered by seq;
   filter active=1 when querying the live conversation after Rewrite/Seed records)

Examples:
  await sessions.sql("SELECT doc_id, title, used_ms FROM sessions WHERE project_id = ? ORDER BY used_ms DESC LIMIT 20", [projectId])
  await sessions.sql("SELECT m.doc_id, m.seq, m.role, substr(m.text,1,200) FROM messages_fts f JOIN messages m USING (project_id, doc_id, seq) WHERE messages_fts MATCH ? ORDER BY bm25(messages_fts) LIMIT 20", ["migration"])
  await sessions.sql("SELECT model, COUNT(*) turns, SUM(input_tokens) inp, SUM(output_tokens) out FROM messages WHERE role='assistant' AND active=1 GROUP BY model")"#;

/// System-prompt docs scoped to the active session.
pub fn sql_docs(project_id: &str, doc_id: DocId) -> String {
    format!("{SQL_DOCS}\nCurrent session: project_id = {project_id:?}, doc_id = {doc_id}")
}

/// The result of a read-only SQL query.
#[derive(Clone, Debug, Serialize)]
pub struct SqlResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    pub row_count: usize,
    pub truncated: bool,
}

pub fn query_readonly(
    local: &LocalStore,
    sql: &str,
    params: &[Value],
    limit: Option<usize>,
) -> Result<SqlResult, String> {
    local.flush();
    let trimmed = sql.trim();
    if trimmed.is_empty() {
        return Err("SQL query is empty".into());
    }
    let max_rows = limit.unwrap_or(DEFAULT_SQL_LIMIT).clamp(1, MAX_SQL_LIMIT);
    let mut conn = open_read_conn(local.db_path())?;
    conn.authorizer(Some(readonly_authorizer))
        .map_err(|e| e.to_string())?;
    let started = Instant::now();
    conn.progress_handler(10_000, Some(move || started.elapsed() > SQL_TIMEOUT))
        .map_err(|e| e.to_string())?;

    let mut stmt = conn.prepare(trimmed).map_err(|e| e.to_string())?;
    let columns: Vec<String> = stmt.column_names().map(|s| s.to_string()).collect();
    let col_count = columns.len();
    let sql_params: Vec<SqlValue> = params.iter().map(json_to_sql).collect();
    let mut iter = stmt
        .query(rusqlite::params_from_iter(sql_params.iter()))
        .map_err(|e| e.to_string())?;

    let mut rows = Vec::new();
    let mut truncated = false;
    while let Some(row) = iter.next().map_err(|e| e.to_string())? {
        if rows.len() >= max_rows {
            truncated = true;
            break;
        }
        let mut out_row = Vec::with_capacity(col_count);
        for idx in 0..col_count {
            let value = row.get_ref(idx).map_err(|e| e.to_string())?;
            out_row.push(sql_to_json(value));
        }
        rows.push(out_row);
    }
    let row_count = rows.len();
    Ok(SqlResult {
        columns,
        rows,
        row_count,
        truncated,
    })
}

fn readonly_authorizer(ctx: AuthContext<'_>) -> Authorization {
    match ctx.action {
        AuthAction::Select | AuthAction::Recursive => Authorization::Allow,
        AuthAction::Read { table_name, .. } => {
            if allowed_table(table_name) {
                Authorization::Allow
            } else {
                Authorization::Deny
            }
        }
        AuthAction::Function { function_name } => {
            if function_name.eq_ignore_ascii_case("load_extension") {
                Authorization::Deny
            } else {
                Authorization::Allow
            }
        }
        // FTS5 reads PRAGMA data_version internally to validate its cache.
        AuthAction::Pragma {
            pragma_name,
            pragma_value: None,
        } if pragma_name.eq_ignore_ascii_case("data_version") => Authorization::Allow,
        _ => Authorization::Deny,
    }
}

fn allowed_table(name: &str) -> bool {
    if name.is_empty() {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "projects"
            | "sessions"
            | "slots"
            | "messages"
            | "messages_fts"
            | "sqlite_master"
            | "sqlite_schema"
    ) || lower.starts_with("messages_fts_")
}

fn json_to_sql(value: &Value) -> SqlValue {
    match value {
        Value::Null => SqlValue::Null,
        Value::Bool(b) => SqlValue::Integer(i64::from(*b)),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                SqlValue::Integer(i)
            } else if let Some(u) = n.as_u64() {
                SqlValue::Integer(u as i64)
            } else {
                SqlValue::Real(n.as_f64().unwrap_or(0.0))
            }
        }
        Value::String(s) => SqlValue::Text(s.clone()),
        Value::Array(_) | Value::Object(_) => SqlValue::Text(value.to_string()),
    }
}

fn sql_to_json(value: ValueRef<'_>) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(f) => json!(f),
        ValueRef::Text(bytes) => json!(String::from_utf8_lossy(bytes)),
        ValueRef::Blob(bytes) => json!(format!("<blob {} bytes>", bytes.len())),
    }
}

pub struct SqlTools {
    pub local: LocalStore,
    pub project_id: String,
    pub doc_id: DocId,
}

impl shroom_js::Host for SqlTools {
    fn names(&self) -> &[&'static str] {
        &["sessions.sql", "sessions.schema"]
    }

    fn target(&self, name: &str, args: &[Value]) -> String {
        if name == "sessions.sql" {
            let sql = args
                .first()
                .and_then(Value::as_str)
                .unwrap_or_default()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if sql.chars().count() > PREVIEW_CHARS {
                let cut: String = sql.chars().take(PREVIEW_CHARS).collect();
                format!("{cut}…")
            } else {
                sql
            }
        } else {
            String::new()
        }
    }

    fn timeout(&self, name: &str, _args: &[Value]) -> Option<Duration> {
        match name {
            "sessions.sql" => Some(SQL_TIMEOUT + Duration::from_secs(2)),
            _ => None,
        }
    }

    fn call<'a>(&'a self, name: &'a str, args: Vec<Value>) -> shroom_js::HostFuture<'a> {
        Box::pin(async move {
            match name {
                "sessions.schema" => {
                    let docs = sql_docs(&self.project_id, self.doc_id);
                    Ok((Value::String(docs), "schema".into()))
                }
                "sessions.sql" => {
                    let sql = args
                        .first()
                        .and_then(Value::as_str)
                        .ok_or_else(|| "sessions.sql expects a SQL string".to_string())?
                        .to_string();
                    let (params, limit) = match args.get(1) {
                        Some(Value::Array(arr)) => (arr.clone(), None),
                        Some(Value::Object(obj)) => {
                            let params = obj
                                .get("params")
                                .and_then(Value::as_array)
                                .cloned()
                                .unwrap_or_default();
                            let limit =
                                obj.get("limit").and_then(Value::as_u64).map(|n| n as usize);
                            (params, limit)
                        }
                        _ => (Vec::new(), None),
                    };
                    let local = self.local.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        local.query_readonly(&sql, &params, limit)
                    })
                    .await
                    .map_err(|e| format!("sql task failed: {e}"))??;
                    let summary = if result.truncated {
                        format!("{} rows (truncated)", result.row_count)
                    } else {
                        format!("{} rows", result.row_count)
                    };
                    let value = serde_json::to_value(result).map_err(|e| e.to_string())?;
                    Ok((value, summary))
                }
                other => Err(format!("unknown function {other}")),
            }
        })
    }
}
