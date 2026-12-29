//! `--replay-legacy-wal`: the explicit opt-in for an older-format log that only its header ties to the store.

use std::path::Path;
use std::process::Command;

use mq_db::internal::page::{PAGE_HEADER_SIZE, PAGE_SIZE, compute_checksum};
use mq_db::{DocumentStore, SqlEngine};

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_mq-db"))
}

fn patch_version(path: &Path, version: u32) {
    let mut bytes = std::fs::read(path).unwrap();
    let at = PAGE_HEADER_SIZE + 4;
    bytes[at..at + 4].copy_from_slice(&version.to_le_bytes());
    let mut page = [0u8; PAGE_SIZE];
    page.copy_from_slice(&bytes[..PAGE_SIZE]);
    bytes[4..8].copy_from_slice(&compute_checksum(&page).to_le_bytes());
    std::fs::write(path, bytes).unwrap();
}

fn build(text: &str) -> DocumentStore {
    let mut s = DocumentStore::new();
    s.register_table("notes", vec!["body".into()], vec![vec![text.to_string()]])
        .unwrap();
    s
}

fn body(db: &Path) -> String {
    let mut s = DocumentStore::load(db).unwrap().into_in_memory().unwrap();
    s.load_all_blocks().unwrap();
    s.load_all_indexes().unwrap();
    let e = SqlEngine::new(&s).unwrap();
    e.execute("SELECT body FROM notes").unwrap().text_rows()[0][0].clone()
}

/// A v8 store whose log matches only by header and holds an unapplied commit.
fn unproven_log_store(db: &Path) {
    build("red").save(db).unwrap();
    let live = DocumentStore::open(db).unwrap();
    live.enable_wal().unwrap();
    SqlEngine::new(&live)
        .unwrap()
        .execute("UPDATE notes SET body = 'tan'")
        .unwrap();
    drop(live);
    build("sky").save(db).unwrap();
    patch_version(db, 8);
}

#[test]
fn yes_alone_does_not_replay_an_unproven_v8_log() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("store.mq-db");
    unproven_log_store(&db);
    let wal = mq_db::internal::wal::path_for(&db);
    let log = std::fs::read(&wal).unwrap();

    let out = bin()
        .args(["--yes", "list", "-d"])
        .arg(&db)
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("--replay-legacy-wal"), "{err}");
    assert_eq!(DocumentStore::file_version(&db).unwrap(), 8);
    assert_eq!(std::fs::read(&wal).unwrap(), log);
}

#[test]
fn no_migrate_conflicts_with_migrating_flags_on_either_side_of_the_subcommand() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("store.mq-db");
    unproven_log_store(&db);
    let wal = mq_db::internal::wal::path_for(&db);
    let log = std::fs::read(&wal).unwrap();

    let cases: [&[&str]; 6] = [
        &["--no-migrate", "--replay-legacy-wal", "list"],
        &["--no-migrate", "list", "--replay-legacy-wal"],
        &["--replay-legacy-wal", "list", "--no-migrate"],
        &["--no-migrate", "--yes", "list"],
        &["--no-migrate", "list", "--yes"],
        &["--yes", "list", "--no-migrate"],
    ];
    for args in cases {
        let out = bin().args(args).arg("-d").arg(&db).output().unwrap();
        assert!(!out.status.success(), "{args:?} was accepted");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("--no-migrate"), "{args:?}: {err}");
        assert_eq!(DocumentStore::file_version(&db).unwrap(), 8, "{args:?}");
        assert_eq!(std::fs::read(&wal).unwrap(), log, "{args:?}");
    }
}

#[test]
fn replay_flag_migrates_and_applies_the_pending_commit() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("store.mq-db");
    unproven_log_store(&db);

    let out = bin()
        .args(["--replay-legacy-wal", "list", "-d"])
        .arg(&db)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        DocumentStore::file_version(&db).unwrap(),
        mq_db::internal::page::FILE_VERSION
    );
    assert_eq!(body(&db), "tan");
}

#[test]
fn a_commit_after_migrating_a_logged_v8_store_restores_from_backup() {
    use mq_db::backup::{self, Target};
    use std::path::Path;

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("store.mq-db");
    let mut s = DocumentStore::new();
    s.upsert_document(Path::new("a.md"), "# A\n").unwrap();
    s.save_as_v9(&db).unwrap();
    DocumentStore::open_as_v9(&db)
        .unwrap()
        .enable_wal()
        .unwrap();
    patch_version(&db, 8);
    DocumentStore::migrate(&db).unwrap();

    let bk = dir.path().join("bk");
    backup::take_backup(&db, &bk).unwrap();
    let mut live = DocumentStore::open(&db).unwrap();
    live.upsert_document(Path::new("b.md"), "# B\n").unwrap();
    drop(live);
    backup::archive_wal(&db, &bk).unwrap();

    let out = dir.path().join("restored.mq-db");
    backup::restore(&bk, Target::Latest, &out).unwrap();
    let paths = |p: &Path| {
        let mut v: Vec<_> = DocumentStore::load(p)
            .unwrap()
            .documents()
            .iter()
            .filter_map(|d| d.path.as_ref().map(|x| x.display().to_string()))
            .collect();
        v.sort();
        v
    };
    assert_eq!(paths(&out), ["a.md", "b.md"]);
}
