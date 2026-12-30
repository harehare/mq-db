//! Crash recovery and continuity of the write-ahead log.

use mq_db::internal::page::Generation;
use mq_db::{DocumentStore, internal::wal};
use std::path::{Path, PathBuf};

fn seed(dir: &Path) -> PathBuf {
    let db = dir.join("s.mq-db");
    let mut s = DocumentStore::new();
    s.upsert_document(Path::new("a.md"), "# A\n").unwrap();
    s.save(&db).unwrap();
    db
}

/// Reads the file as it is, without the recovery a writable open performs.
fn paths(db: &Path) -> Vec<String> {
    let s = DocumentStore::load(db).unwrap();
    s.documents()
        .iter()
        .filter_map(|d| d.path.as_ref().map(|p| p.display().to_string()))
        .collect()
}

fn commits(db: &Path) -> Vec<Generation> {
    let mut g = wal::Groups::open(&wal::path_for(db)).unwrap();
    let mut v = Vec::new();

    while let Some(group) = g.next_group() {
        v.push(group.commit.generation);
    }

    v
}

#[test]
fn every_commit_after_enabling_is_logged_with_rising_generations() {
    let dir = tempfile::tempdir().unwrap();
    let db = seed(dir.path());
    let mut s = DocumentStore::open(&db).unwrap();
    let h = s.enable_wal().unwrap();
    assert_eq!(Some(h.base_generation), s.generation());
    assert!(
        s.enable_wal().is_err(),
        "a second log must not replace the first"
    );
    s.upsert_document(Path::new("b.md"), "# B\n").unwrap();
    s.upsert_document(Path::new("b.md"), "# B2\n").unwrap();
    assert!(s.remove_document(Path::new("a.md")).unwrap());
    let g = s.generation().unwrap();
    drop(s);
    assert_eq!(
        commits(&db),
        (h.base_generation.get() + 1..=g.get())
            .map(Generation::new)
            .collect::<Vec<_>>()
    );
    assert_eq!(wal::read_header(&wal::path_for(&db)).unwrap(), h);
}

#[test]
fn the_log_is_picked_up_again_after_a_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let db = seed(dir.path());
    let mut s = DocumentStore::open(&db).unwrap();
    s.enable_wal().unwrap();
    s.upsert_document(Path::new("b.md"), "# B\n").unwrap();
    drop(s);
    let mut s = DocumentStore::open(&db).unwrap();
    s.upsert_document(Path::new("c.md"), "# C\n").unwrap();
    drop(s);
    let c = commits(&db);
    assert_eq!(c.len(), 2);
    assert_eq!(c[1], c[0].next().unwrap());
    assert_eq!(paths(&db), ["a.md", "b.md", "c.md"]);
}

#[test]
fn a_commit_that_reached_the_log_but_not_the_file_is_redone() {
    let dir = tempfile::tempdir().unwrap();
    let db = seed(dir.path());
    let mut s = DocumentStore::open(&db).unwrap();
    s.enable_wal().unwrap();
    s.upsert_document(Path::new("b.md"), "# B\n").unwrap();
    // The file as it was one commit ago: what a crash between the log sync
    // and the superblock write leaves behind.
    let before = dir.path().join("before.mq-db");
    std::fs::copy(&db, &before).unwrap();
    s.upsert_document(Path::new("c.md"), "# C\n").unwrap();
    let want = s.generation().unwrap();
    drop(s);
    std::fs::copy(&before, &db).unwrap();
    assert_eq!(
        paths(&db),
        ["a.md", "b.md"],
        "the file alone is one commit behind"
    );

    let s = DocumentStore::open(&db).unwrap();
    assert_eq!(s.generation(), Some(want));
    drop(s);
    assert_eq!(paths(&db), ["a.md", "b.md", "c.md"]);
    assert_eq!(
        *commits(&db).last().unwrap(),
        want,
        "the log continues, no new timeline"
    );
}

#[test]
fn a_torn_log_tail_is_cut_off_and_the_store_still_opens() {
    let dir = tempfile::tempdir().unwrap();
    let db = seed(dir.path());
    let mut s = DocumentStore::open(&db).unwrap();
    s.enable_wal().unwrap();
    s.upsert_document(Path::new("b.md"), "# B\n").unwrap();
    drop(s);
    let log = wal::path_for(&db);
    let good = std::fs::metadata(&log).unwrap().len();
    // Half a record: a crash while the next commit was being logged.
    let mut bytes = std::fs::read(&log).unwrap();
    bytes.extend_from_slice(&[1, 0x20, 0x00, 0x00, 0x00, 9, 9, 9]);
    std::fs::write(&log, &bytes).unwrap();
    let mut s = DocumentStore::open(&db).unwrap();
    assert_eq!(std::fs::metadata(&log).unwrap().len(), good);
    s.upsert_document(Path::new("c.md"), "# C\n").unwrap();
    drop(s);
    assert_eq!(commits(&db).len(), 2);
}

#[test]
fn a_replaced_store_file_starts_a_new_timeline_and_keeps_the_old_log() {
    let dir = tempfile::tempdir().unwrap();
    let db = seed(dir.path());
    let mut s = DocumentStore::open(&db).unwrap();
    let first = s.enable_wal().unwrap();
    s.upsert_document(Path::new("b.md"), "# B\n").unwrap();
    drop(s);

    // Vacuum rewrites the file, so the old log no longer describes it.
    let mut s = DocumentStore::open(&db).unwrap();
    s.vacuum(&db).unwrap();
    drop(s);
    let s = DocumentStore::open(&db).unwrap();
    let now = wal::read_header(&wal::path_for(&db)).unwrap();
    assert_ne!(now.timeline, first.timeline);
    assert_eq!(Some(now.base_generation), s.generation());
    drop(s);
    let old = dir
        .path()
        .join(format!("s.mq-db.wal.{}.old", first.timeline));
    assert!(
        old.exists(),
        "the old log is kept for restoring from older backups"
    );
    assert_eq!(wal::read_header(&old).unwrap(), first);

    // The new timeline works.
    let mut s = DocumentStore::open(&db).unwrap();
    s.upsert_document(Path::new("c.md"), "# C\n").unwrap();
    drop(s);
    assert_eq!(commits(&db).len(), 1);
}

#[test]
fn a_store_without_a_log_is_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let db = seed(dir.path());
    let mut s = DocumentStore::open(&db).unwrap();
    s.upsert_document(Path::new("b.md"), "# B\n").unwrap();
    drop(s);
    assert!(!wal::path_for(&db).exists());
}

#[test]
fn a_different_file_at_the_same_generation_is_not_mistaken_for_the_logged_one() {
    let dir = tempfile::tempdir().unwrap();
    let db = seed(dir.path());
    let mut s = DocumentStore::open(&db).unwrap();
    let first = s.enable_wal().unwrap();
    s.upsert_document(Path::new("b.md"), "# B\n").unwrap();
    let generation = s.generation().unwrap();
    drop(s);

    // A different store brought to exactly the same generation.
    let other = dir.path().join("other.mq-db");
    let mut seed2 = DocumentStore::new();
    seed2
        .upsert_document(Path::new("z.md"), "# Z, not A\n")
        .unwrap();
    seed2.save(&other).unwrap();
    let mut o = DocumentStore::open(&other).unwrap();
    o.upsert_document(Path::new("y.md"), "# Y\n").unwrap();
    assert_eq!(o.generation(), Some(generation));
    drop(o);
    std::fs::copy(&other, &db).unwrap();

    let s = DocumentStore::open(&db).unwrap();
    let now = wal::read_header(&wal::path_for(&db)).unwrap();
    assert_ne!(
        now.timeline, first.timeline,
        "the log of the other file must not be continued"
    );
    assert_eq!(Some(now.base_generation), s.generation());
}

/// A store of `n` same-length short documents named `<prefix>NNN.md`.
fn many(path: &Path, prefix: &str, n: usize) {
    let mut s = DocumentStore::new();

    for i in 0..n {
        s.upsert_document(Path::new(&format!("{prefix}{i:03}.md")), "# T\n")
            .unwrap();
    }

    s.save(path).unwrap();
}

/// Two segmented stores with identical root pages but different catalogs; the
/// log of the first must never be applied to the second, whether the log is
/// in step with the replacement or one commit ahead of it.
fn replaced_by_same_shape_store(in_step: bool) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("a.mq-db");
    let other = dir.path().join("b.mq-db");
    many(&db, "a", 128);
    many(&other, "b", 128);

    let mut s = DocumentStore::open(&db).unwrap();
    let first = s.enable_wal().unwrap();
    s.upsert_document(Path::new("x000.md"), "# T\n").unwrap();
    drop(s);

    if in_step {
        let mut o = DocumentStore::open(&other).unwrap();
        o.upsert_document(Path::new("y000.md"), "# T\n").unwrap();
    }

    std::fs::copy(&other, &db).unwrap();

    let s = DocumentStore::open(&db).unwrap();
    let now = wal::read_header(&wal::path_for(&db)).unwrap();
    assert_ne!(now.timeline, first.timeline, "foreign log was continued");
    drop(s);
    let got = paths(&db);
    assert!(!got.iter().any(|p| p == "x000.md"), "foreign commit leaked");
    assert!(got.iter().all(|p| p != "a000.md"));
}

#[test]
fn a_same_shape_segmented_replacement_is_not_mistaken_for_the_logged_store() {
    replaced_by_same_shape_store(false);
}

#[test]
fn a_same_shape_segmented_replacement_in_step_with_the_log_is_not_continued() {
    replaced_by_same_shape_store(true);
}
