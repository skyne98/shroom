//! The engine asks a store for a session's data and never names a path:
//! blob slots are key-value strings and transcript logs are line sequences.

use shroom_backend::{Directory, Slot, Store, store::Memory};

#[test]
fn a_directory_keeps_each_slot_and_log_in_its_own_file() {
    let dir = std::env::temp_dir().join(format!("shroom-store-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = Directory::new(&dir);

    assert_eq!(store.read_log(7), None);
    store.write_log(7, &["hi".to_string()]);
    store.write(7, Slot::Live, "shroom-run 1 x\nsegments");
    store.write_log(9, &["two".to_string()]);

    assert_eq!(store.read_log(7).as_deref(), Some("hi\n"));
    assert_eq!(store.log_docs(), vec![7, 9]);
    assert_eq!(store.docs(Slot::Live), vec![7]);
    // One file per slot/log: <doc>.log and <doc>.live.
    assert!(dir.join("7.log").is_file() && dir.join("7.live").is_file());

    store.remove(7, Slot::Live);
    assert_eq!(store.read(7, Slot::Live), None);
    assert_eq!(store.docs(Slot::Live), Vec::<u64>::new());

    store.remove_log(7);
    assert_eq!(store.read_log(7), None);
    assert_eq!(store.log_docs(), vec![9]);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn memory_behaves_the_same_and_supports_append() {
    let store = Memory::new();
    assert_eq!(store.docs(Slot::Live), Vec::<u64>::new());
    store.write(3, Slot::Live, "run");
    assert_eq!(store.read(3, Slot::Live).as_deref(), Some("run"));
    assert_eq!(store.docs(Slot::Live), vec![3]);
    assert_eq!(store.log_docs(), Vec::<u64>::new());
    store.remove(3, Slot::Live);
    assert_eq!(store.read(3, Slot::Live), None);

    assert!(store.append_log(3, 0, &["one".to_string()]));
    assert!(!store.append_log(3, 5, &["bad".to_string()]));
    assert!(store.append_log(3, 1, &["two".to_string()]));
    assert_eq!(store.read_log(3).as_deref(), Some("one\ntwo\n"));
    assert_eq!(store.log_docs(), vec![3]);
    store.remove_log(3);
    assert_eq!(store.read_log(3), None);
}
