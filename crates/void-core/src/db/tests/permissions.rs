#![cfg(unix)]

use super::*;

use std::os::unix::fs::PermissionsExt;

fn mode(path: &std::path::Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn open_creates_owner_only_store_and_database_files() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    let path = store.join("void.db");

    let db = Database::open(&path).unwrap();
    db.set_sync_state("c", "k", "v").unwrap();

    assert_eq!(mode(&store), 0o700, "store directory");
    for name in ["void.db", "void.db-wal", "void.db-shm"] {
        let file = store.join(name);
        assert!(file.exists(), "{name} exists while the database is open");
        assert_eq!(mode(&file), 0o600, "{name}");
    }
}

#[test]
fn open_tightens_an_existing_world_readable_database() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    let path = store.join("void.db");
    drop(Database::open(&path).unwrap());
    std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

    let _db = Database::open(&path).unwrap();

    assert_eq!(mode(&store), 0o700);
    assert_eq!(mode(&path), 0o600);
    assert_eq!(mode(&store.join("void.db-wal")), 0o600);
}

#[test]
fn open_memory_path_creates_no_file() {
    let db = Database::open(std::path::Path::new(":memory:")).unwrap();
    db.set_sync_state("c", "k", "v").unwrap();
    assert!(!std::path::Path::new(":memory:").exists());
}
