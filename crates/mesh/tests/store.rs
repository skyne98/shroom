use std::time::{Duration, SystemTime};

use shroom_backend::store::{Slot, Store};
use shroom_mesh::{Local, migrate_project};

fn temp(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "shroom-store-{name}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn sessions_and_documents_survive_a_restart_on_mycelium() {
    let dir = temp("restart");
    let project = dir.join("project");
    let node = dir.join("mycelium");
    {
        let local = Local::open(&node).unwrap();
        let store = local.store(&project);
        store.write(7, Slot::Document, r#"{"id":7,"title":"kept","body":"hi"}"#);
        store.write(
            7,
            Slot::Log,
            r#"{"kind":"user_message","author":"u","device":"d","text":"hi","images":[]}"#,
        );
        store.write(7, Slot::Live, "run");
        store.write(7, Slot::Shared, "dev.7");
        store.set_used(
            7,
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000),
        );
        assert_eq!(store.docs(Slot::Document), vec![7]);
        assert_eq!(store.docs(Slot::Log), vec![7]);
        assert_eq!(
            store.used(7),
            Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000))
        );
    }
    // Drop joined the node thread and closed its files: opening the same
    // directory again reads what was stored.
    let local = Local::open(&node).unwrap();
    let store = local.store(&project);
    assert_eq!(
        store.read(7, Slot::Document).as_deref(),
        Some(r#"{"id":7,"title":"kept","body":"hi"}"#)
    );
    assert_eq!(store.read(7, Slot::Live).as_deref(), Some("run"));
    assert_eq!(store.read(7, Slot::Shared).as_deref(), Some("dev.7"));
    assert_eq!(store.docs(Slot::Log), vec![7]);
    assert_eq!(
        store.used(7),
        Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000))
    );
    store.remove_used(7);
    assert_eq!(store.used(7), None);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn old_session_files_are_migrated_once_and_removed() {
    let dir = temp("migrate");
    let project = dir.join("project");
    let conversations = project.join("conversations");
    std::fs::create_dir_all(&conversations).unwrap();
    let doc = r#"{"id":3,"title":"old","body":"a body"}"#;
    std::fs::write(project.join("3.json"), doc).unwrap();
    std::fs::create_dir_all(project.join("models")).unwrap();
    std::fs::write(
        project.join("models").join("3.json"),
        r#"{"model":"m","effort":null}"#,
    )
    .unwrap();
    let legacy_msg = r#"[{"role":"user","content":[{"type":"text","text":"from json"}]}]"#;
    let map_msg = r#"[{"role":"user","content":[{"type":"text","text":"from map"}]}]"#;
    std::fs::write(conversations.join("3.json"), legacy_msg).unwrap();
    std::fs::write(conversations.join("3.log"), "log line").unwrap();
    std::fs::write(conversations.join("3.live"), "live body").unwrap();
    std::fs::write(conversations.join("3.shared"), "dev.3").unwrap();
    std::fs::write(conversations.join("4.json"), legacy_msg).unwrap();
    let old_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
    let file = std::fs::File::options()
        .write(true)
        .open(project.join("3.json"))
        .unwrap();
    file.set_modified(old_time).unwrap();

    let local = Local::open(dir.join("mycelium")).unwrap();
    let store = local.store(&project);
    store.write_key("5.json", map_msg).unwrap();
    assert!(migrate_project(&local, &project).unwrap() >= 7);
    assert_eq!(store.read(3, Slot::Document).as_deref(), Some(doc));
    assert_eq!(store.read(3, Slot::Log).as_deref(), Some("log line"));
    assert!(
        store
            .read(4, Slot::Log)
            .is_some_and(|log| log.contains("from json")),
        "disk .json converts to .log when .log is absent"
    );
    assert!(
        store
            .read(5, Slot::Log)
            .is_some_and(|log| log.contains("from map")),
        "legacy map .json converts to .log and is removed"
    );
    assert_eq!(store.read_key("3.json"), None);
    assert_eq!(store.read_key("4.json"), None);
    assert_eq!(store.read_key("5.json"), None);
    assert_eq!(store.read(3, Slot::Live).as_deref(), Some("live body"));
    assert_eq!(store.read(3, Slot::Shared).as_deref(), Some("dev.3"));
    assert_eq!(
        store.read(3, Slot::Model).as_deref(),
        Some(r#"{"model":"m","effort":null}"#)
    );
    assert_eq!(store.used(3), Some(old_time));
    assert!(!project.join("3.json").exists());
    assert!(!conversations.exists(), "the old slot directory is gone");
    assert!(
        !project.join("models").exists(),
        "the old model directory is gone"
    );
    // Migration is idempotent once the files are gone.
    assert_eq!(migrate_project(&local, &project).unwrap(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}
