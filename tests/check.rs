use std::path::{Path, PathBuf};

use mq_db::{
    DocumentStore, SqlEngine, backup,
    internal::page::{PAGE_SIZE, compute_checksum},
};

fn store(dir: &Path) -> PathBuf {
    let db = dir.join("s.mq-db");
    let mut s = DocumentStore::new();

    for i in 0..70 {
        s.upsert_document(
            Path::new(&format!("{i}.md")),
            &format!("---\ntags: [a]\nn: .nan\n---\n# Quokka {i}\n\nzebra\n"),
        )
        .unwrap();
    }

    for sql in [
        "CREATE TABLE t (id INTEGER, emb TEXT)",
        "INSERT INTO t VALUES (1, '[1,0]'), (2, '[0,1]')",
        "CREATE INDEX i ON t USING hnsw (emb)",
        "CREATE VIEW v AS SELECT * FROM t",
    ] {
        s.execute_sql_mut(sql).unwrap();
    }
    s.save(&db).unwrap();
    db
}

fn patch(db: &Path, page_type: u32, from: &[u8], to: &[u8]) {
    let mut bytes = std::fs::read(db).unwrap();
    let mut hits = 0;

    for page in bytes.as_chunks_mut::<PAGE_SIZE>().0 {
        if page[..4] != page_type.to_le_bytes() {
            continue;
        }

        while let Some(at) = page.windows(from.len()).position(|w| w == from) {
            page[at..at + to.len()].copy_from_slice(to);
            hits += 1;
        }

        let sum = compute_checksum(page);
        page[4..8].copy_from_slice(&sum.to_le_bytes());
    }

    assert!(hits > 0, "nothing to patch");
    std::fs::write(db, bytes).unwrap();
}

fn flip(db: &Path, page: usize) {
    let mut bytes = std::fs::read(db).unwrap();
    bytes[page * PAGE_SIZE + 100] ^= 0xff;
    std::fs::write(db, bytes).unwrap();
}

fn assert_problem(db: &Path, text: &str) {
    let r = backup::check(db);
    assert!(!r.ok);
    assert!(
        r.problems.iter().any(|p| p.contains(text)),
        "{:?}",
        r.problems
    );
}

#[test]
fn a_healthy_store_has_no_findings() {
    let dir = tempfile::tempdir().unwrap();
    let db = store(dir.path());
    let r = backup::check(&db);
    assert!(r.ok, "{:?}", r.problems);
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    assert_eq!(r.superblocks, Some(["previous", "current"]));
    assert_eq!(r.documents, Some(70));
    assert_eq!(
        r.reachable_pages.unwrap() + r.unreachable_pages.unwrap(),
        r.physical_pages.unwrap()
    );
}

#[test]
fn a_damaged_previous_superblock_is_only_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    let db = store(dir.path());
    flip(&db, 1);
    let r = backup::check(&db);
    assert!(r.ok, "{:?}", r.problems);
    assert_eq!(r.superblocks, Some(["damaged", "current"]));
    assert!(!r.warnings.is_empty());
}

#[test]
fn a_damaged_unreachable_page_is_only_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    let db = store(dir.path());
    let mut bytes = std::fs::read(&db).unwrap();
    bytes.extend(vec![7u8; PAGE_SIZE + 10]);
    std::fs::write(&db, bytes).unwrap();
    let r = backup::check(&db);
    assert!(r.ok, "{:?}", r.problems);
    assert!(r.warnings.iter().any(|w| w.contains("unreachable")));
    assert!(r.warnings.iter().any(|w| w.contains("partial page")));
}

#[test]
fn a_truncated_file_is_a_problem() {
    let dir = tempfile::tempdir().unwrap();
    let db = store(dir.path());
    let bytes = std::fs::read(&db).unwrap();
    std::fs::write(&db, &bytes[..bytes.len() - PAGE_SIZE]).unwrap();
    let r = backup::check(&db);
    assert!(!r.ok);
    assert!(
        r.problems.iter().any(|p| p.contains("commits")),
        "{:?}",
        r.problems
    );
}

/// Patches the last page holding document records, where only indexes are.
fn patch_an_index(db: &Path, from: &[u8], to: &[u8]) {
    let mut bytes = std::fs::read(db).unwrap();
    let page = bytes
        .as_chunks_mut::<PAGE_SIZE>()
        .0
        .iter_mut()
        .rev()
        .find(|p| p[..4] == 9u32.to_le_bytes() && p.windows(from.len()).any(|w| w == from))
        .expect("an index holds the term");

    while let Some(at) = page.windows(from.len()).position(|w| w == from) {
        page[at..at + to.len()].copy_from_slice(to);
    }

    let sum = compute_checksum(page);
    page[4..8].copy_from_slice(&sum.to_le_bytes());
    std::fs::write(db, bytes).unwrap();
}

#[test]
fn an_index_that_disagrees_with_its_document_is_a_problem() {
    let dir = tempfile::tempdir().unwrap();
    let db = store(dir.path());
    patch_an_index(&db, b"zebra", b"zebrb");
    assert_problem(&db, "does not match its blocks");
    assert!(DocumentStore::verify(&db).is_err());
}

#[test]
fn a_zone_map_that_disagrees_with_its_document_is_a_problem() {
    let dir = tempfile::tempdir().unwrap();
    let db = store(dir.path());
    patch(&db, 2, b"Quokka", b"Quokkb");
    assert_problem(&db, "zone map");
}

#[test]
fn a_log_from_another_store_is_a_problem() {
    let dir = tempfile::tempdir().unwrap();
    let db = store(dir.path());
    let other_dir = tempfile::tempdir().unwrap();
    let other = store(other_dir.path());
    let mut s = DocumentStore::open(&other).unwrap();
    s.enable_wal().unwrap();
    s.upsert_document(Path::new("x.md"), "# X\n").unwrap();
    drop(s);
    let mut s = DocumentStore::open(&db).unwrap();
    s.upsert_document(Path::new("y.md"), "# Y\n").unwrap();
    drop(s);
    std::fs::copy(
        mq_db::internal::wal::path_for(&other),
        format!("{}.wal", db.display()),
    )
    .unwrap();
    assert_problem(&db, "does not continue");
    assert_eq!(backup::check(&db).wal.unwrap().state, "out_of_step");
}

fn pragma(store: &DocumentStore) -> Vec<Vec<String>> {
    SqlEngine::new(store)
        .unwrap()
        .execute("PRAGMA integrity_check")
        .unwrap()
        .text_rows()
}

#[test]
fn pragma_reports_ok_however_the_store_was_opened() {
    let dir = tempfile::tempdir().unwrap();
    let db = store(dir.path());
    let open = |db: &Path| DocumentStore::open(db).unwrap();
    let lazy = |db: &Path| DocumentStore::open_lazy(db).unwrap().into_unchanging();
    let load = |db: &Path| DocumentStore::load(db).unwrap().into_unchanging();

    for store in [open(&db), lazy(&db), load(&db)] {
        assert_eq!(pragma(&store), [["ok", "ok"]]);
    }
}

#[test]
fn pragma_reports_damage_and_needs_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let db = store(dir.path());
    let open = DocumentStore::open_lazy(&db).unwrap();
    patch_an_index(&db, b"zebra", b"zebrb");
    let rows = pragma(&open);
    assert!(rows.iter().all(|r| r[0] == "error"), "{rows:?}");

    let memory = DocumentStore::new();
    let engine = SqlEngine::new(&memory).unwrap();
    assert!(engine.execute("PRAGMA integrity_check").is_err());
}

#[cfg(unix)]
#[test]
fn a_store_without_write_access_can_be_checked() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let db = store(dir.path());
    std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o444)).unwrap();
    let open = DocumentStore::open_lazy(&db).unwrap();
    assert_eq!(pragma(&open), [["ok", "ok"]]);
}

#[test]
fn a_log_one_commit_ahead_is_redo_pending() {
    let dir = tempfile::tempdir().unwrap();
    let db = store(dir.path());
    let mut s = DocumentStore::open(&db).unwrap();
    s.enable_wal().unwrap();
    s.upsert_document(Path::new("x.md"), "# X\n").unwrap();
    let before = std::fs::read(&db).unwrap();
    s.upsert_document(Path::new("y.md"), "# Y\n").unwrap();
    drop(s);
    std::fs::write(&db, before).unwrap();
    let r = backup::check(&db);
    assert!(r.ok, "{:?}", r.problems);
    assert_eq!(r.wal.unwrap().state, "redo_pending");
}

#[test]
fn a_check_beside_a_live_writer_finds_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = store(dir.path());
    let mut writer = DocumentStore::open(&db).unwrap();
    writer.enable_wal().unwrap();
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            for i in 0.. {
                if done.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }

                writer
                    .upsert_document(Path::new("live.md"), &format!("# {i}\n"))
                    .unwrap();
            }
        });
        let found: Vec<_> = (0..40).map(|_| backup::check(&db)).collect();
        done.store(true, std::sync::atomic::Ordering::Relaxed);

        for r in found {
            assert!(r.ok, "{:?}", r.problems);
        }
    });
}
