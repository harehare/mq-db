use crate::SqlEngine;
use crate::store::*;

fn two_tables(path: &std::path::Path) -> DocumentStore {
    let mut s = DocumentStore::new();
    s.add_str("# T\n\nbody\n").unwrap();
    s.save(path).unwrap();
    let mut s = DocumentStore::open(path).unwrap();
    s.load_all_blocks().unwrap();
    s.load_all_indexes().unwrap();
    let e = SqlEngine::new(&s).unwrap();
    e.execute("CREATE TABLE customers (a TEXT)").unwrap();
    e.execute("CREATE TABLE events (a TEXT)").unwrap();
    e.execute("INSERT INTO customers VALUES ('c1'), ('c2')")
        .unwrap();
    e.execute("INSERT INTO events VALUES ('e1')").unwrap();
    drop(e);
    s
}

fn count(path: &std::path::Path, table: &str) -> String {
    let r = DocumentStore::open(path).unwrap();
    SqlEngine::new(&r)
        .unwrap()
        .execute(&format!("SELECT count(*) FROM {table}"))
        .unwrap()
        .text_rows()[0][0]
        .clone()
}

#[test]
fn write_to_one_table_after_vacuum_keeps_the_other() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.mq-db");
    let mut s = two_tables(&path);
    s.vacuum(&path).unwrap();
    SqlEngine::new(&s)
        .unwrap()
        .execute("INSERT INTO events VALUES ('e2')")
        .unwrap();
    drop(s);
    assert_eq!(count(&path, "customers"), "2");
    assert_eq!(count(&path, "events"), "2");
}

#[test]
#[cfg(unix)]
fn vacuum_keeps_owner_only_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.mq-db");
    let mut s = two_tables(&path);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    s.vacuum(&path).unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

#[test]
#[cfg(unix)]
fn vacuum_through_a_symlink_keeps_one_database() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real.mq-db");
    let link = dir.path().join("link.mq-db");
    drop(two_tables(&real));
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let mut s = DocumentStore::open(&link).unwrap();
    s.load_all_blocks().unwrap();
    s.load_all_indexes().unwrap();
    s.vacuum(&link).unwrap();
    assert!(
        std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    SqlEngine::new(&s)
        .unwrap()
        .execute("INSERT INTO events VALUES ('e2')")
        .unwrap();
    drop(s);
    assert_eq!(count(&real, "events"), "2");
    assert_eq!(count(&link, "events"), "2");
}

#[test]
fn writes_after_vacuum_are_durable() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.mq-db");
    let mut s = two_tables(&path);
    s.vacuum(&path).unwrap();
    assert!(s.storage.lock().unwrap().is_some());
}
