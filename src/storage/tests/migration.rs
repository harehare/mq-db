use super::*;

#[test]
fn opening_unrecognised_version_file_fails_with_clear_error() {
    let path = test_file_path("unrecognised-version-header");
    cleanup(&path);

    let mut store = DocumentStore::new();
    store.add_str("# Hello\n\nBody\n").unwrap();
    store.save(&path).unwrap();
    // Not in `page::LEGACY_VERSIONS`: neither the strict `open` path nor
    // the tolerant `load` path should accept it.
    patch_version(&path, 2);

    let err = DocumentStore::load(&path)
        .err()
        .expect("expected version rejection");
    assert!(err.to_string().contains("unsupported file version"));

    cleanup(&path);
}

#[test]
fn open_rejects_legacy_version_and_points_to_migrate() {
    let path = test_file_path("legacy-version-open");
    cleanup(&path);

    let mut store = DocumentStore::new();
    store.add_str("# Hello\n\nBody\n").unwrap();
    store.save(&path).unwrap();
    patch_version(&path, 4);

    let err = DocumentStore::open(&path)
        .err()
        .expect("open() must not silently mix legacy and current index bytes");
    assert!(err.to_string().contains("migrate"));

    cleanup(&path);
}

#[test]
fn load_reads_legacy_version_file_and_rebuilds_term_index() {
    use crate::SqlEngine;

    let path = test_file_path("legacy-version-load");
    cleanup(&path);

    let mut store = DocumentStore::new();
    store
        .add_str("# Doc\n\nThe quick brown fox jumps over the lazy dog\n")
        .unwrap();
    store.save(&path).unwrap();
    patch_version(&path, 4);

    assert_eq!(DocumentStore::file_version(&path).unwrap(), 4);

    // `load` never trusts persisted index bytes (see `build_or_load_index_at`),
    // so it can read a legacy file straight away, including full-text
    // search, which requires the TermIndex that v4 files don't have on disk.
    let mut opened = DocumentStore::load(&path).unwrap();
    opened.load_all_indexes().unwrap();
    let engine = SqlEngine::new(&opened).unwrap();
    let out = engine
        .execute("SELECT content FROM blocks WHERE match(content, 'fox dog')")
        .unwrap();
    assert_eq!(out.text_rows().len(), 1);

    cleanup(&path);
}

#[test]
fn load_reads_v5_file_and_rebuilds_bm25_corpus_stats() {
    use crate::SqlEngine;

    let path = test_file_path("legacy-v5-load");
    cleanup(&path);

    let mut store = DocumentStore::new();
    store
        .add_str("# Doc\n\nThe quick brown fox jumps over the lazy dog\n")
        .unwrap();
    store.save(&path).unwrap();
    patch_version(&path, 5);

    let mut opened = DocumentStore::load(&path).unwrap();
    opened.load_all_indexes().unwrap();
    let engine = SqlEngine::new(&opened).unwrap();
    let out = engine
        .execute(
            "SELECT content FROM blocks WHERE block_type = 'paragraph'
             ORDER BY bm25(content, 'fox') DESC LIMIT 1",
        )
        .unwrap();
    assert_eq!(
        out.text_rows()[0][0],
        "The quick brown fox jumps over the lazy dog"
    );

    cleanup(&path);
}

#[test]
fn inline_v8_store_reads_then_migrates_before_segmented_writes() {
    let path = test_file_path("v8-inline");
    cleanup(&path);
    let mut store = DocumentStore::new();
    store.add_str("# A\n").unwrap();
    store.save(&path).unwrap();
    patch_version(&path, 8);

    assert_eq!(DocumentStore::file_version(&path).unwrap(), 8);
    assert_eq!(DocumentStore::load(&path).unwrap().documents().len(), 1);
    assert!(
        DocumentStore::open(&path).is_err(),
        "v8 must not be written in place"
    );

    assert_eq!(DocumentStore::migrate(&path).unwrap(), 8);
    let mut s = DocumentStore::open(&path).unwrap();
    for i in 0..100 {
        s.upsert_document(Path::new(&format!("d{i}.md")), "# D\n")
            .unwrap();
    }
    drop(s);
    assert_eq!(DocumentStore::load(&path).unwrap().documents().len(), 101);
    cleanup(&path);
}

#[rstest::rstest]
#[case::v8(8)]
#[case::v9(9)]
#[case::v10(10)]
fn migrating_folds_in_a_commit_that_only_reached_the_log(#[case] version: u32) {
    let path = test_file_path(&format!("v{version}-pending-wal"));
    cleanup(&path);
    let mut store = DocumentStore::new();
    store.add_str("# A\n").unwrap();
    store.save(&path).unwrap();
    let mut live = DocumentStore::open(&path).unwrap();
    live.enable_wal().unwrap();
    live.upsert_document(Path::new("one.md"), "# One\n")
        .unwrap();
    let behind = path.with_extension("behind");
    std::fs::copy(&path, &behind).unwrap();
    live.upsert_document(Path::new("two.md"), "# Two\n")
        .unwrap();
    drop(live);
    // Crash between the log sync and the superblock write: the file is
    // one commit behind the log.
    std::fs::copy(&behind, &path).unwrap();
    std::fs::remove_file(&behind).unwrap();
    patch_version(&path, version);

    assert_eq!(DocumentStore::migrate(&path).unwrap(), version);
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
    assert_eq!(paths(&path), ["one.md", "two.md"]);
    let wal = crate::wal::path_for(&path);
    assert!(wal.exists(), "a new log timeline replaces the old one");
    let name = wal.file_name().unwrap().to_string_lossy().into_owned();
    let kept = std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .filter_map(Result::ok)
        .any(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            n.starts_with(&name) && n.ends_with(".old")
        });
    assert!(kept, "old log is preserved");
    drop(DocumentStore::open(&path).unwrap());
    assert_eq!(paths(&path), ["one.md", "two.md"]);
    cleanup(&path);
}

fn old_logs(path: &Path) -> Vec<String> {
    let name = crate::wal::path_for(path)
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(&name) && n.ends_with(".old"))
        .collect()
}

fn note_body(path: &Path) -> String {
    let mut s = DocumentStore::load(path).unwrap();
    s.load_all_blocks().unwrap();
    s.load_all_indexes().unwrap();
    let e = crate::SqlEngine::new(&s).unwrap();
    e.execute("SELECT body FROM notes").unwrap().text_rows()[0][0].clone()
}

#[test]
fn migrating_a_logged_v8_store_keeps_logging_on_a_new_timeline() {
    let path = test_file_path("v8-keeps-wal");
    cleanup(&path);
    let mut store = DocumentStore::new();
    store.upsert_document(Path::new("a.md"), "# A\n").unwrap();
    store.save(&path).unwrap();
    let live = DocumentStore::open(&path).unwrap();
    let old = live.enable_wal().unwrap();
    drop(live);
    patch_version(&path, 8);

    assert_eq!(DocumentStore::migrate(&path).unwrap(), 8);
    assert_eq!(old_logs(&path).len(), 1, "old timeline is archived");
    let wal = crate::wal::path_for(&path);
    let header = crate::wal::read_header(&wal).expect("migrated store keeps a log");
    assert_ne!(header.timeline, old.timeline);

    let mut s = DocumentStore::open(&path).unwrap();
    s.upsert_document(Path::new("b.md"), "# B\n").unwrap();
    let g = s.generation().unwrap();
    drop(s);
    let mut groups = crate::wal::Groups::open(&wal).unwrap();
    assert_eq!(groups.next_group().unwrap().commit.generation, g);
    cleanup(&path);
}

#[cfg(any(unix, windows))]
#[test]
fn migrating_through_a_symlink_keeps_the_link_and_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data.mq-db");
    let alias = dir.path().join("alias.mq-db");
    let mut store = DocumentStore::new();
    store.upsert_document(Path::new("a.md"), "# A\n").unwrap();
    store.save(&path).unwrap();
    DocumentStore::open(&path).unwrap().enable_wal().unwrap();
    patch_version(&path, 8);
    #[cfg(unix)]
    std::os::unix::fs::symlink(&path, &alias).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_file(&path, &alias).unwrap();

    assert_eq!(DocumentStore::migrate(&alias).unwrap(), 8);
    assert!(std::fs::symlink_metadata(&alias).unwrap().is_symlink());
    assert_eq!(
        DocumentStore::file_version(&path).unwrap(),
        crate::storage::page::FILE_VERSION
    );

    let wal = crate::wal::path_for(&alias);
    let mut s = DocumentStore::open(&alias).unwrap();
    s.upsert_document(Path::new("b.md"), "# B\n").unwrap();
    let g = s.generation().unwrap();
    drop(s);
    let mut groups = crate::wal::Groups::open(&wal).unwrap();
    assert_eq!(groups.next_group().unwrap().commit.generation, g);
}

#[test]
fn migrating_an_unlogged_v8_store_stays_unlogged() {
    let path = test_file_path("v8-no-wal");
    cleanup(&path);
    let mut store = DocumentStore::new();
    store.upsert_document(Path::new("a.md"), "# A\n").unwrap();
    store.save(&path).unwrap();
    patch_version(&path, 8);
    DocumentStore::migrate(&path).unwrap();
    assert!(!crate::wal::path_for(&path).exists());
    cleanup(&path);
}

#[rstest::rstest]
#[case::v8(8)]
#[case::v9(9)]
#[case::v10(10)]
fn migrating_refuses_a_log_that_only_matches_by_catalog_shape(#[case] version: u32) {
    let path = test_file_path(&format!("v{version}-stale-wal"));
    cleanup(&path);
    let build = |text: &str| {
        let mut s = DocumentStore::new();
        s.register_table("notes", vec!["body".into()], vec![vec![text.to_string()]]);
        s
    };
    build("red").save(&path).unwrap();
    let live = DocumentStore::open(&path).unwrap();
    live.enable_wal().unwrap();
    {
        let e = crate::SqlEngine::new(&live).unwrap();
        e.execute("UPDATE notes SET body = 'tan'").unwrap();
    }
    drop(live);
    // Replaced by a same-shaped store; the log stays behind.
    build("sky").save(&path).unwrap();
    patch_version(&path, version);
    let wal = crate::wal::path_for(&path);
    let log_before = std::fs::read(&wal).unwrap();

    let err = DocumentStore::migrate(&path).unwrap_err().to_string();
    assert!(err.contains("write-ahead log"), "{err}");
    assert_eq!(DocumentStore::file_version(&path).unwrap(), version);
    assert_eq!(std::fs::read(&wal).unwrap(), log_before, "log preserved");
    assert_eq!(note_body(&path), "sky");

    // Explicit confirmation replays it.
    DocumentStore::migrate_replaying_legacy_log(&path).unwrap();
    assert_eq!(note_body(&path), "tan");
    cleanup(&path);
}

#[rstest::rstest]
#[case::v8(8)]
#[case::v9(9)]
#[case::v10(10)]
fn migrating_needs_opt_in_for_a_pending_first_logged_commit(#[case] version: u32) {
    let path = test_file_path(&format!("v{version}-first-commit-wal"));
    cleanup(&path);
    let mut s = DocumentStore::new();
    s.register_table("notes", vec!["body".into()], vec![vec!["red".to_string()]]);
    s.save(&path).unwrap();
    let live = DocumentStore::open(&path).unwrap();
    live.enable_wal().unwrap();
    let behind = path.with_extension("behind");
    std::fs::copy(&path, &behind).unwrap();
    crate::SqlEngine::new(&live)
        .unwrap()
        .execute("UPDATE notes SET body = 'tan'")
        .unwrap();
    drop(live);
    std::fs::copy(&behind, &path).unwrap();
    std::fs::remove_file(&behind).unwrap();
    patch_version(&path, version);

    let err = DocumentStore::migrate(&path).unwrap_err().to_string();
    assert!(err.contains(&format!("v{version} store")), "{err}");
    assert_eq!(note_body(&path), "red");

    DocumentStore::migrate_replaying_legacy_log(&path).unwrap();
    assert_eq!(note_body(&path), "tan");
    cleanup(&path);
}

#[rstest::rstest]
#[case::v9(9)]
#[case::v10(10)]
fn older_store_reads_but_is_not_written_until_migrated(#[case] version: u32) {
    let path = test_file_path(&format!("v{version}-read-only"));
    cleanup(&path);
    let mut store = DocumentStore::new();
    store.add_str("# A\n").unwrap();
    store.save(&path).unwrap();
    patch_version(&path, version);

    assert!(DocumentStore::open(&path).is_err());
    let before = std::fs::read(&path).unwrap();
    let mut storage = Storage::open(&path).unwrap();
    let err = storage.flush_catalog(&CatalogRef::default()).unwrap_err();
    assert!(
        err.to_string().contains(&format!("format v{version}")),
        "{err}"
    );
    drop(storage);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    cleanup(&path);
}

#[test]
fn a_newer_format_than_this_build_knows_is_rejected() {
    let path = test_file_path("v-future");
    cleanup(&path);
    let mut store = DocumentStore::new();
    store.add_str("# A\n").unwrap();
    store.save(&path).unwrap();
    patch_version(&path, crate::storage::page::FILE_VERSION + 1);
    assert!(DocumentStore::load(&path).is_err());
    cleanup(&path);
}

#[test]
fn migrate_rewrites_legacy_file_to_current_version() {
    let path = test_file_path("legacy-version-migrate");
    cleanup(&path);

    let mut store = DocumentStore::new();
    store
        .add_str("# Doc\n\nThe quick brown fox jumps over the lazy dog\n")
        .unwrap();
    store.save(&path).unwrap();
    patch_version(&path, 4);

    let old_version = DocumentStore::migrate(&path).unwrap();
    assert_eq!(old_version, 4);
    assert_eq!(
        DocumentStore::file_version(&path).unwrap(),
        crate::storage::page::FILE_VERSION
    );

    // Now current, so the strict `open` path (used for in-place writes)
    // accepts it too.
    DocumentStore::open(&path).unwrap();

    // A second migrate() call on an already-current file is a no-op that
    // reports its own (current) version rather than erroring.
    assert_eq!(
        DocumentStore::migrate(&path).unwrap(),
        crate::storage::page::FILE_VERSION
    );

    cleanup(&path);
}

#[test]
fn open_read_only_tolerates_a_partial_trailing_page_on_v8() {
    use crate::storage::page::PAGE_SIZE;
    use std::io::{Seek, SeekFrom, Write};

    let path = test_file_path("v8-partial-tail");
    cleanup(&path);

    let mut storage = Storage::create(&path).unwrap();
    storage.flush_catalog(&CatalogRef::default()).unwrap();
    drop(storage);

    // Simulate a concurrent writer mid-append: extra bytes past the
    // committed length, short of a full page and unreferenced by any
    // superblock.
    let mut file = OpenOptions::new().write(true).open(&path).unwrap();
    file.seek(SeekFrom::End(0)).unwrap();
    file.write_all(&[0u8; PAGE_SIZE / 2]).unwrap();
    drop(file);

    Storage::open_read_only(&path).expect("v8 open must tolerate a torn tail");
    cleanup(&path);
}

#[test]
fn open_rejects_unaligned_legacy_file() {
    use crate::storage::page::PAGE_SIZE;
    use std::io::{Seek, SeekFrom, Write};

    let path = test_file_path("legacy-unaligned-tail");
    cleanup(&path);

    let mut store = DocumentStore::new();
    store.add_str("# Hello\n\nBody\n").unwrap();
    store.save(&path).unwrap();
    patch_version(&path, 4);

    let mut file = OpenOptions::new().write(true).open(&path).unwrap();
    file.seek(SeekFrom::End(0)).unwrap();
    file.write_all(&[0u8; PAGE_SIZE / 2]).unwrap();
    drop(file);

    let err = Storage::open_read_only(&path)
        .err()
        .expect("legacy formats still require page-aligned files");
    assert!(err.to_string().contains("not aligned"));
    cleanup(&path);
}

/// A v9 writer drops constraints, so a constrained store must not stay v9.
#[test]
fn migrating_v9_keeps_constraints_and_moves_past_older_writers() {
    let path = test_file_path("v9-constraints");
    cleanup(&path);
    let store = DocumentStore::new();
    crate::sql::SqlEngine::new(&store)
        .unwrap()
        .execute("CREATE TABLE users (id TEXT PRIMARY KEY)")
        .unwrap();
    store.save(&path).unwrap();
    patch_version(&path, 9);
    assert!(DocumentStore::open(&path).is_err());

    assert_eq!(DocumentStore::migrate(&path).unwrap(), 9);
    assert!(DocumentStore::file_version(&path).unwrap() > 9);
    let s = DocumentStore::open(&path).unwrap();
    let engine = crate::sql::SqlEngine::new(&s).unwrap();
    engine.execute("INSERT INTO users VALUES ('1')").unwrap();
    assert!(engine.execute("INSERT INTO users VALUES ('1')").is_err());
    cleanup(&path);
}

/// Every version this build reads is readable with `load`, and only the current
/// one is opened for writing in place; the rest are told to migrate.
#[rstest::rstest]
fn only_the_current_version_opens_for_writing(
    #[values(
        FormatVersion::V4,
        FormatVersion::V5,
        FormatVersion::V6,
        FormatVersion::V7,
        FormatVersion::V8,
        FormatVersion::V9,
        FormatVersion::V10,
        FormatVersion::V11
    )]
    version: FormatVersion,
) {
    let path = test_file_path(&format!("readable-v{version}"));
    cleanup(&path);
    let mut store = DocumentStore::new();
    store.add_str("# A\n").unwrap();
    store.save(&path).unwrap();
    patch_version(&path, version.get());

    assert_eq!(DocumentStore::file_version(&path).unwrap(), version.get());
    assert_eq!(DocumentStore::load(&path).unwrap().documents().len(), 1);
    match DocumentStore::open(&path) {
        Ok(_) => assert!(version.is_current(), "v{version} must not open for writing"),
        Err(e) => {
            assert!(!version.is_current(), "{e}");
            assert!(e.to_string().contains("migrate"), "{e}");
        }
    }
    cleanup(&path);
}

/// The values above must cover every readable version, so a new one is not
/// silently left untested.
#[test]
fn the_version_sweep_covers_every_readable_version() {
    assert_eq!(FormatVersion::readable().len(), 8);
}
