use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, UNIX_EPOCH};

use rusqlite::params;
use serde_json::json;

use crate::store::{Slot, Store};

use super::schema::{SCHEMA_VERSION, open_write_conn};
use super::{DB_FILE, LocalStore, project_segment};

fn temp_dir(tag: &str) -> PathBuf {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("shroom-sqlite-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    dir
}

fn lines(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn assert_fts_integrity(db_path: &Path) {
    let conn = open_write_conn(db_path).unwrap();
    conn.execute_batch("INSERT INTO messages_fts(messages_fts) VALUES('integrity-check');")
        .expect("messages_fts integrity-check failed");
}

#[test]
fn app_store_read_your_writes_and_persists_across_reopen() {
    let dir = temp_dir("app-rw");
    let local = LocalStore::open(&dir).unwrap();
    let app = local.app();
    app.set("settings", r#"{"a":1}"#);
    app.set_bytes("ext/demo.wasm", b"\0asm");
    assert_eq!(app.get("settings").as_deref(), Some(r#"{"a":1}"#));
    assert_eq!(
        app.get_bytes("ext/demo.wasm").as_deref(),
        Some(b"\0asm".as_slice())
    );
    assert_eq!(
        app.keys_with_prefix("ext/").unwrap(),
        vec!["ext/demo.wasm".to_string()]
    );
    app.set("keys", r#"{"SECRET":"nope"}"#);
    app.flush();

    drop(local);
    let reopened = LocalStore::open(&dir).unwrap();
    let app = reopened.app();
    assert_eq!(app.get("settings").as_deref(), Some(r#"{"a":1}"#));
    assert_eq!(app.get("keys").as_deref(), Some(r#"{"SECRET":"nope"}"#));
    app.remove("settings");
    assert_eq!(app.get("settings"), None);
    app.flush();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rejects_invalid_app_keys() {
    let dir = temp_dir("bad-keys");
    let local = LocalStore::open(&dir).unwrap();
    let app = local.app();
    assert!(app.set_checked("", "x").is_err());
    assert!(app.set_checked("/lead", "x").is_err());
    assert!(app.set_checked("trail/", "x").is_err());
    assert!(app.set_checked("a/../b", "x").is_err());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn session_indexing_fts_move_and_readonly_security() {
    let dir = temp_dir("sql");
    let local = LocalStore::open(&dir).unwrap();
    let app = local.app();
    app.set_checked("keys", r#"{"API_KEY":"supersecret"}"#)
        .unwrap();

    let proj = Path::new("/home/fox/Project/shroom");
    let store = local.store(proj);
    store
        .write_checked(
            1,
            Slot::Document,
            r#"{"id":1,"title":"Migrate to SQLite","body":"hi"}"#,
        )
        .unwrap();
    let log = lines(concat!(
        r#"{"kind":"user_message","text":"let us switch to sqlite with FTS5 search"}"#,
        "\n",
        r#"{"kind":"assistant_message","model":"claude-sonnet","content":[{"type":"text","text":"Done switching storage engine"}],"stop_reason":"end_turn","usage":{"input_tokens":100,"output_tokens":40}}"#,
    ));
    store.write_log_checked(1, &log).unwrap();
    assert_fts_integrity(local.db_path());

    let res = local
        .query_readonly(
            "SELECT m.doc_id, m.seq, m.role, m.model, m.input_tokens FROM messages_fts f JOIN messages m USING (project_id, doc_id, seq) WHERE messages_fts MATCH ? ORDER BY bm25(messages_fts)",
            &[json!("sqlite")],
            None,
        )
        .unwrap();
    assert_eq!(res.row_count, 1);
    assert_eq!(res.rows[0][0], json!(1));
    assert_eq!(res.rows[0][2], json!("user"));

    let usage = local
        .query_readonly(
            "SELECT SUM(input_tokens), SUM(output_tokens) FROM messages WHERE role = 'assistant' AND active = 1",
            &[],
            None,
        )
        .unwrap();
    assert_eq!(usage.rows[0], vec![json!(100), json!(40)]);

    // Secrets and mutations are blocked.
    assert!(
        local
            .query_readonly("SELECT * FROM app_kv", &[], None)
            .is_err()
    );
    assert!(
        local
            .query_readonly("SELECT * FROM meta", &[], None)
            .is_err()
    );
    assert!(
        local
            .query_readonly("DELETE FROM sessions", &[], None)
            .is_err()
    );
    assert!(
        local
            .query_readonly("PRAGMA journal_mode = DELETE", &[], None)
            .is_err()
    );

    // Atomic move keeps FTS integrity and updates project_id.
    let other = Path::new("/home/fox/Project/other");
    let moved = local.move_session(proj, other, 1).unwrap();
    assert_eq!(moved, 1);
    assert!(store.read(1, Slot::Document).is_none());
    let other_store = local.store(other);
    assert!(other_store.read(1, Slot::Document).is_some());
    assert_eq!(other_store.log_docs(), vec![1]);
    let moved_fts = local
        .query_readonly(
            "SELECT project_id FROM messages_fts WHERE messages_fts MATCH 'sqlite'",
            &[],
            None,
        )
        .unwrap();
    assert_eq!(moved_fts.rows[0][0], json!(project_segment(other)));
    assert_fts_integrity(local.db_path());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn lossless_unknown_lines_and_rewrite_round_trip_and_rewind() {
    let dir = temp_dir("lossless");
    let local = LocalStore::open(&dir).unwrap();
    let store = local.store(Path::new("/home/fox/Project/lossless"));

    let u0 = r#"{"kind":"user_message","text":"before snapshot"}"#.to_string();
    let custom = r#"{"kind":"future_record_v9","payload":{"x":42}}"#.to_string();
    let rewrite = r#"{"kind":"rewrite","records":[{"kind":"user_message","text":"folded fresh"}]}"#
        .to_string();
    let follow = r#"{"kind":"user_message","text":"after snapshot"}"#.to_string();

    // 1. Unknown/future lines are preserved byte-for-byte and stay out of FTS5.
    store
        .write_log_checked(1, &[u0.clone(), custom.clone()])
        .unwrap();
    assert_eq!(
        store.read_log(1).as_deref(),
        Some(format!("{u0}\n{custom}\n").as_str())
    );
    let hits = local
        .query_readonly(
            "SELECT seq FROM messages_fts WHERE messages_fts MATCH 'future_record_v9'",
            &[],
            None,
        )
        .unwrap();
    assert_eq!(hits.row_count, 0);
    assert_fts_integrity(local.db_path());

    // 2. Rewrite preserves verbatim wrapper line, deactivates old rows in FTS5,
    //    indexes folded inner records, and allows O(delta) append afterward.
    let full = vec![u0.clone(), custom.clone(), rewrite.clone(), follow.clone()];
    store.write_log_checked(1, &full).unwrap();
    assert_eq!(
        store.read_log(1).as_deref(),
        Some(format!("{u0}\n{custom}\n{rewrite}\n{follow}\n").as_str())
    );

    let old_hits = local
        .query_readonly(
            "SELECT text FROM messages_fts WHERE messages_fts MATCH 'before'",
            &[],
            None,
        )
        .unwrap();
    assert_eq!(old_hits.row_count, 0, "pre-rewrite message must leave FTS");
    let fresh_hits = local
        .query_readonly(
            "SELECT text FROM messages_fts WHERE messages_fts MATCH 'folded'",
            &[],
            None,
        )
        .unwrap();
    assert_eq!(fresh_hits.row_count, 1);
    let follow_hits = local
        .query_readonly(
            "SELECT text FROM messages_fts WHERE messages_fts MATCH 'after'",
            &[],
            None,
        )
        .unwrap();
    assert_eq!(follow_hits.row_count, 1);
    assert_fts_integrity(local.db_path());

    // Appending after Rewrite keeps the Rewrite wrapper rowid unchanged.
    let rw_rowid_before: i64 = local
        .reader
        .lock()
        .unwrap()
        .query_row(
            "SELECT rowid FROM messages WHERE doc_id = 1 AND kind = 'rewrite'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let follow2 = r#"{"kind":"user_message","text":"second follow up"}"#.to_string();
    let mut extended = full.clone();
    extended.push(follow2.clone());
    store.write_log_checked(1, &extended).unwrap();
    let rw_rowid_after: i64 = local
        .reader
        .lock()
        .unwrap()
        .query_row(
            "SELECT rowid FROM messages WHERE doc_id = 1 AND kind = 'rewrite'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        rw_rowid_before, rw_rowid_after,
        "Rewrite must not trigger full rebuild on append"
    );
    assert_fts_integrity(local.db_path());

    // 3. Rewinding past Rewrite reactivates the surviving pre-rewrite message
    //    and keeps unknown lines inactive.
    store
        .write_log_checked(1, &[u0.clone(), custom.clone()])
        .unwrap();
    let reactivated = local
        .query_readonly(
            "SELECT text FROM messages_fts WHERE messages_fts MATCH 'before'",
            &[],
            None,
        )
        .unwrap();
    assert_eq!(reactivated.row_count, 1);
    let fresh_gone = local
        .query_readonly(
            "SELECT text FROM messages_fts WHERE messages_fts MATCH 'folded'",
            &[],
            None,
        )
        .unwrap();
    assert_eq!(fresh_gone.row_count, 0);
    let unknown_still_inactive: i64 = local
        .reader
        .lock()
        .unwrap()
        .query_row(
            "SELECT active FROM messages WHERE doc_id = 1 AND kind = 'unknown'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(unknown_still_inactive, 0);
    assert_fts_integrity(local.db_path());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn remove_log_and_remove_doc_prune_orphan_sessions_symmetrically() {
    let dir = temp_dir("prune");
    let local = LocalStore::open(&dir).unwrap();
    let store = local.store(Path::new("/home/fox/Project/prune"));

    let u = vec![r#"{"kind":"user_message","text":"ephemeral"}"#.to_string()];
    store
        .write_checked(1, Slot::Document, r#"{"id":1,"title":"A"}"#)
        .unwrap();
    store.write_log_checked(1, &u).unwrap();

    // Remove doc first: session stays alive because log still exists.
    store.remove_checked(1, Slot::Document).unwrap();
    let count_mid: i64 = local
        .reader
        .lock()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM sessions WHERE doc_id = 1", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(count_mid, 1);

    // Now remove log: orphaned session row must be pruned symmetrically.
    store.remove_log_checked(1).unwrap();
    let count_end: i64 = local
        .reader
        .lock()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM sessions WHERE doc_id = 1", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(count_end, 0);
    assert_fts_integrity(local.db_path());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn fast_append_checks_base_seq_and_coalesces_in_writer() {
    let dir = temp_dir("append");
    let local = LocalStore::open(&dir).unwrap();
    let store = local.store(Path::new("/home/fox/Project/append"));

    let line =
        |i: usize, word: &str| format!(r#"{{"kind":"user_message","text":"{word} msg {i}"}}"#);
    // Seed 5 sessions x 1,000 messages = 5,000 rows.
    for doc in 1..=5u64 {
        let batch: Vec<String> = (0..1000).map(|i| line(i, "seedword")).collect();
        store.write_log_checked(doc, &batch).unwrap();
    }

    // Wrong base_seq is rejected cleanly without mutating the DB.
    assert!(
        !store
            .append_log_checked(1, 999, &[line(1000, "nope")])
            .unwrap()
    );

    // Exact base_seq appends in O(delta) with zero prefix scan.
    let start = Instant::now();
    assert!(
        store
            .append_log_checked(1, 1000, &[line(1000, "freshappend")])
            .unwrap()
    );
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_millis(500),
        "append took {elapsed:?}"
    );

    let hits = local
        .query_readonly(
            "SELECT doc_id, seq FROM messages_fts WHERE messages_fts MATCH 'freshappend'",
            &[],
            None,
        )
        .unwrap();
    assert_eq!(hits.rows, vec![vec![json!(1), json!(1000)]]);

    // Async read-your-writes: queued append waits on read_log().
    assert!(store.append_log(1, 1001, &[line(1001, "queuedone")]));
    assert!(store.append_log(1, 1002, &[line(1002, "queuedtwo")]));
    let text = store.read_log(1).unwrap();
    assert!(text.contains("queuedone") && text.contains("queuedtwo"));

    // No duplicate rows in slots.
    let dup_slots: i64 = local
        .reader
        .lock()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM slots WHERE slot = 'log'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(dup_slots, 0);

    // Covering PK index on log_docs().
    assert_eq!(store.log_docs(), vec![1, 2, 3, 4, 5]);
    assert_fts_integrity(local.db_path());

    // Non-contiguous async append returns false cleanly.
    store.write_log(2, &[line(0, "a")]);
    assert!(!store.append_log(2, 5, &[line(5, "bad")]));
    store.flush();

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn migrates_legacy_disk_store_files() {
    let dir = temp_dir("migrate");
    fs::create_dir_all(dir.join("app/ext")).unwrap();
    fs::write(dir.join("app/settings"), br#"{"theme":"dark"}"#).unwrap();
    fs::write(dir.join("app/ext/goal.wasm"), b"\0asm").unwrap();
    let seg = project_segment(Path::new("/home/fox/demo"));
    let pdir = dir.join("projects").join(&seg);
    fs::create_dir_all(&pdir).unwrap();
    fs::write(
        pdir.join("7.doc"),
        r#"{"id":7,"title":"Old session","body":"x"}"#,
    )
    .unwrap();
    fs::write(
        pdir.join("7.log"),
        r#"{"kind":"user_message","text":"legacy hello world"}"#,
    )
    .unwrap();
    fs::write(pdir.join("7.used"), "1700000000000").unwrap();

    let local = LocalStore::open(&dir).unwrap();
    assert_eq!(
        local.app().get("settings").as_deref(),
        Some(r#"{"theme":"dark"}"#)
    );
    assert_eq!(
        local.app().get_bytes("ext/goal.wasm").as_deref(),
        Some(b"\0asm".as_slice())
    );
    let store = local.store(Path::new("/home/fox/demo"));
    assert!(store.read(7, Slot::Document).is_some());
    assert_eq!(
        store.used(7),
        Some(UNIX_EPOCH + Duration::from_millis(1_700_000_000_000))
    );
    let fts = local
        .query_readonly(
            "SELECT doc_id FROM messages_fts WHERE messages_fts MATCH 'legacy'",
            &[],
            None,
        )
        .unwrap();
    assert_eq!(fts.rows[0][0], json!(7));
    assert_fts_integrity(local.db_path());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn sql_host_exposes_schema_and_limits_rows_and_multi_handle_wal_works() {
    let dir = temp_dir("host-wal");
    let local_a = LocalStore::open(&dir).unwrap();
    let local_b = LocalStore::open(&dir).unwrap();
    let proj = Path::new("/home/fox/wal");
    let seg = project_segment(proj);

    let store_a = local_a.store(proj);
    for id in 1..=5 {
        store_a
            .write_checked(
                id,
                Slot::Document,
                &json!({"id": id, "title": format!("Session {id}"), "body": "b"}).to_string(),
            )
            .unwrap();
    }
    let store_b = local_b.store(proj);
    assert_eq!(store_b.docs(Slot::Document), vec![1, 2, 3, 4, 5]);

    let host = local_b.sql_host(&seg, 1);
    assert_eq!(host.names(), &["sessions.sql", "sessions.schema"]);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let (schema, _) = host.call("sessions.schema", vec![]).await.unwrap();
        assert!(schema.as_str().unwrap().contains(&seg));

        let (val, summary) = host
            .call(
                "sessions.sql",
                vec![
                    json!("SELECT doc_id, title FROM sessions ORDER BY doc_id"),
                    json!({ "limit": 2 }),
                ],
            )
            .await
            .unwrap();
        assert_eq!(val["row_count"], json!(2));
        assert_eq!(val["truncated"], json!(true));
        assert!(summary.contains("truncated"));
    });

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn upgrades_standalone_fts_and_legacy_log_slots_via_user_version() {
    let dir = temp_dir("v0-upgrade");
    let db = dir.join(DB_FILE);
    let proj = Path::new("/home/fox/Project/legacy-slots");
    let pid = project_segment(proj);
    let raw1 = r#"{"kind":"user_message","text":"rescued from legacy slot"}"#;
    let raw2 = r#"{"kind":"user_message","text":"already indexed version"}"#;
    let stale2 = r#"{"kind":"user_message","text":"stale duplicate slot"}"#;

    {
        let conn = open_write_conn(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE slots (
                project_id TEXT NOT NULL, doc_id INTEGER NOT NULL, slot TEXT NOT NULL,
                value TEXT NOT NULL, updated_at INTEGER NOT NULL,
                PRIMARY KEY (project_id, doc_id, slot)
            );
            CREATE TABLE messages (
                project_id TEXT NOT NULL, doc_id INTEGER NOT NULL, seq INTEGER NOT NULL,
                role TEXT NOT NULL, kind TEXT NOT NULL, model TEXT, stop_reason TEXT,
                text TEXT NOT NULL, input_tokens INTEGER, output_tokens INTEGER,
                cache_read INTEGER, cache_write INTEGER, tool_names TEXT, raw_json TEXT NOT NULL,
                PRIMARY KEY (project_id, doc_id, seq)
            );
            CREATE VIRTUAL TABLE messages_fts USING fts5(
                text, project_id UNINDEXED, doc_id UNINDEXED, seq UNINDEXED, role UNINDEXED,
                tokenize = 'porter unicode61'
            );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO slots VALUES (?1, 1, 'log', ?2, 0)",
            params![&pid, format!("{raw1}\n")],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO slots VALUES (?1, 2, 'log', ?2, 0)",
            params![&pid, format!("{stale2}\n")],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages VALUES (?1, 2, 0, 'user', 'user_message', NULL, NULL, 'already indexed version', NULL, NULL, NULL, NULL, NULL, ?2)",
            params![&pid, raw2],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages_fts VALUES ('already indexed version', ?1, 2, 0, 'user')",
            params![&pid],
        )
        .unwrap();
    }

    let local = LocalStore::open(&dir).unwrap();
    let store = local.store(proj);

    let version: i32 = local
        .reader
        .lock()
        .unwrap()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, SCHEMA_VERSION);

    let left: i64 = local
        .reader
        .lock()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM slots WHERE slot = 'log'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(left, 0);

    assert!(
        store
            .read_log(1)
            .unwrap()
            .contains("rescued from legacy slot")
    );
    let read2 = store.read_log(2).unwrap();
    assert!(read2.contains("already indexed version"));
    assert!(!read2.contains("stale duplicate slot"));
    assert_eq!(store.log_docs(), vec![1, 2]);
    assert_fts_integrity(local.db_path());

    let fts = local
        .query_readonly(
            "SELECT doc_id FROM messages_fts WHERE messages_fts MATCH 'rescued'",
            &[],
            None,
        )
        .unwrap();
    assert_eq!(fts.rows, vec![vec![json!(1)]]);

    let _ = fs::remove_dir_all(&dir);
}
