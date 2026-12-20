//! The engine asks a store for a session's files and never names a path: the
//! same text goes to a directory today and to a stream later.

use shroom_backend::{Directory, Slot, Store, store::Memory};

#[test]
fn a_directory_keeps_each_slot_in_its_own_file() {
    let dir = std::env::temp_dir().join(format!("shroom-store-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = Directory::new(&dir);

    assert_eq!(store.read(7, Slot::Log), None);
    store.write(7, Slot::Log, "hi");
    store.write(7, Slot::Live, "shroom-run 1 x\nsegments");
    store.write(9, Slot::Log, "two");

    assert_eq!(store.read(7, Slot::Log).as_deref(), Some("hi"));
    assert_eq!(store.docs(Slot::Log), vec![7, 9]);
    assert_eq!(store.docs(Slot::Live), vec![7]);
    // One file per slot: <doc>.log and <doc>.live.
    assert!(dir.join("7.log").is_file() && dir.join("7.live").is_file());

    store.remove(7, Slot::Live);
    assert_eq!(store.read(7, Slot::Live), None);
    assert_eq!(store.docs(Slot::Live), Vec::<u64>::new());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn memory_behaves_the_same() {
    let store = Memory::new();
    assert_eq!(store.docs(Slot::Live), Vec::<u64>::new());
    store.write(3, Slot::Live, "run");
    assert_eq!(store.read(3, Slot::Live).as_deref(), Some("run"));
    assert_eq!(store.docs(Slot::Live), vec![3]);
    assert_eq!(store.docs(Slot::Log), Vec::<u64>::new());
    store.remove(3, Slot::Live);
    assert_eq!(store.read(3, Slot::Live), None);
}
