use crate::store::*;

fn write_md(dir: &tempfile::TempDir, name: &str, content: &str) -> PathBuf {
    let path = dir.path().join(name);
    std::fs::write(&path, content).unwrap();
    path
}

fn open_for_writes(path: &Path) -> DocumentStore {
    let mut store = DocumentStore::open(path).unwrap();
    store.load_all_blocks().unwrap();
    store.load_all_indexes().unwrap();
    store
}

#[test]
fn auto_vacuum_compacts_once_file_has_grown() {
    let dir = tempfile::tempdir().unwrap();
    let md_path = write_md(&dir, "a.md", "# A\n\nHello\n");
    let db_path = dir.path().join("store.mq-db");
    let mut store = DocumentStore::new();
    let doc_id = store.add_file(&md_path).unwrap();
    store.save(&db_path).unwrap();

    let mut opened = open_for_writes(&db_path);
    opened.set_auto_vacuum(AutoVacuum::new(1, 50));

    for i in 0..5 {
        opened
            .replace_document(doc_id, &format!("# A\n\nHi {i}\n"), Some(md_path.clone()))
            .unwrap();
    }

    let before = opened.storage.lock().unwrap().as_ref().unwrap().num_pages();
    let report = opened.auto_vacuum().unwrap().expect("should vacuum");
    assert_eq!(report.pages_before, before);
    assert!(report.pages_after < before);
    // Compact now: nothing more is due.
    assert!(opened.auto_vacuum().unwrap().is_none());
}

#[test]
fn auto_vacuum_respects_disabled_and_min_pages() {
    let dir = tempfile::tempdir().unwrap();
    let md_path = write_md(&dir, "a.md", "# A\n\nHello\n");
    let db_path = dir.path().join("store.mq-db");
    let mut store = DocumentStore::new();
    let doc_id = store.add_file(&md_path).unwrap();
    store.save(&db_path).unwrap();

    let mut opened = open_for_writes(&db_path);

    for i in 0..5 {
        opened
            .replace_document(doc_id, &format!("# A\n\nHi {i}\n"), Some(md_path.clone()))
            .unwrap();
    }

    // Off by default.
    assert!(opened.auto_vacuum().unwrap().is_none());
    // Below min_pages.
    opened.set_auto_vacuum(AutoVacuum::new(1_000_000, 0));
    assert!(opened.auto_vacuum().unwrap().is_none());
    // Never while a WAL is active.
    opened.set_auto_vacuum(AutoVacuum::new(1, 0));
    opened.enable_wal().unwrap();
    assert!(opened.auto_vacuum().unwrap().is_none());
}

#[test]
fn vacuum_reclaims_space_after_document_replace() {
    let dir = tempfile::tempdir().unwrap();
    let md_path = write_md(&dir, "a.md", "# A\n\nHello\n");
    let db_path = dir.path().join("store.mq-db");

    let mut store = DocumentStore::new();
    let doc_id = store.add_file(&md_path).unwrap();
    store.save(&db_path).unwrap();

    let mut opened = open_for_writes(&db_path);

    for i in 0..5 {
        opened
            .replace_document(
                doc_id,
                &format!("# A\n\nHello {i}\n"),
                Some(md_path.clone()),
            )
            .unwrap();
    }

    let report = opened.vacuum(&db_path).unwrap();
    assert!(
        report.pages_before > report.pages_after,
        "expected reclaim, got before={} after={}",
        report.pages_before,
        report.pages_after
    );

    let reloaded = DocumentStore::load(&db_path).unwrap();
    assert_eq!(reloaded.documents().len(), 1);
    assert!(
        reloaded.documents()[0]
            .blocks
            .iter()
            .any(|b| &*b.content == "Hello 4")
    );
}

#[test]
fn vacuum_reclaims_space_after_drop_table() {
    let dir = tempfile::tempdir().unwrap();
    let md_path = write_md(&dir, "a.md", "# A\n\nHello\n");
    let db_path = dir.path().join("store.mq-db");

    let mut store = DocumentStore::new();
    store.add_file(&md_path).unwrap();
    store.save(&db_path).unwrap();

    let mut opened = open_for_writes(&db_path);
    opened.execute_sql_mut("CREATE TABLE t (x TEXT)").unwrap();

    for i in 0..200 {
        opened
            .execute_sql_mut(&format!("INSERT INTO t VALUES ('row {i}')"))
            .unwrap();
    }

    opened.execute_sql_mut("DROP TABLE t").unwrap();

    let report = opened.vacuum(&db_path).unwrap();
    assert!(
        report.pages_before > report.pages_after,
        "expected reclaim, got before={} after={}",
        report.pages_before,
        report.pages_after
    );
}

#[test]
fn vacuum_is_a_noop_when_nothing_to_reclaim() {
    let dir = tempfile::tempdir().unwrap();
    let md_path = write_md(&dir, "a.md", "# A\n\nHello\n");
    let db_path = dir.path().join("store.mq-db");

    let mut store = DocumentStore::new();
    store.add_file(&md_path).unwrap();
    store.save(&db_path).unwrap();

    let mut opened = open_for_writes(&db_path);
    let report = opened.vacuum(&db_path).unwrap();
    assert_eq!(report.pages_before, report.pages_after);
    assert_eq!(report.bytes_reclaimed(), 0);
}

#[test]
fn vacuum_rejects_in_memory_only_store() {
    let mut store = DocumentStore::new();
    store.add_str("# A\n\nHello\n").unwrap();
    let err = store.vacuum("/tmp/does-not-matter.mq-db").unwrap_err();
    assert!(err.to_string().contains("backing file"));
}

#[test]
fn vacuum_rejects_a_different_target_path() {
    let dir = tempfile::tempdir().unwrap();
    let md_path = write_md(&dir, "a.md", "# A\n\nHello\n");
    let db_path = dir.path().join("store.mq-db");
    let other_path = dir.path().join("other.mq-db");

    let mut store = DocumentStore::new();
    store.add_file(&md_path).unwrap();
    store.save(&db_path).unwrap();

    let mut opened = open_for_writes(&db_path);
    let err = opened.vacuum(&other_path).unwrap_err();
    assert!(err.to_string().contains("not the file"));

    let report = opened.vacuum(&db_path).unwrap();
    assert_eq!(report.pages_before, report.pages_after);
}

#[test]
fn save_rejects_targeting_its_own_open_backing_file() {
    let dir = tempfile::tempdir().unwrap();
    let md_path = write_md(&dir, "a.md", "# A\n\nHello\n");
    let db_path = dir.path().join("store.mq-db");

    let mut store = DocumentStore::new();
    store.add_file(&md_path).unwrap();
    store.save(&db_path).unwrap();

    let mut opened = open_for_writes(&db_path);
    let err = opened.save(&db_path).unwrap_err();
    assert!(err.to_string().contains("vacuum"));

    // The original handle must still be able to commit.
    opened.execute_sql_mut("CREATE TABLE t (x TEXT)").unwrap();
    let reloaded = DocumentStore::load(&db_path).unwrap();
    assert!(reloaded.committed().tables.contains_key("t"));
}

#[test]
fn vacuum_preserves_views_and_custom_tables() {
    let dir = tempfile::tempdir().unwrap();
    let md_path = write_md(&dir, "a.md", "# A\n\nHello\n");
    let db_path = dir.path().join("store.mq-db");

    let mut store = DocumentStore::new();
    store.add_file(&md_path).unwrap();
    store.save(&db_path).unwrap();

    let mut opened = open_for_writes(&db_path);
    opened
        .execute_sql_mut("CREATE VIEW v AS SELECT content FROM blocks WHERE block_type = 'heading'")
        .unwrap();
    opened.execute_sql_mut("CREATE TABLE t (x TEXT)").unwrap();
    opened
        .execute_sql_mut("INSERT INTO t VALUES ('hello')")
        .unwrap();

    opened.vacuum(&db_path).unwrap();

    let out = opened.execute_sql_mut("SELECT content FROM v").unwrap();
    assert_eq!(out.text_rows(), vec![vec!["A".to_string()]]);
    let out = opened.execute_sql_mut("SELECT x FROM t").unwrap();
    assert_eq!(out.text_rows(), vec![vec!["hello".to_string()]]);

    // Also confirm a *fresh* open of the vacuumed file (not just the
    // live handle vacuum() reopened) sees the same state.
    let reloaded = DocumentStore::load(&db_path).unwrap();
    assert_eq!(reloaded.documents().len(), 1);
}

#[test]
#[cfg(unix)]
fn vacuum_locks_the_replacement_inode_against_a_hard_link_alias() {
    let dir = tempfile::tempdir().unwrap();
    let md_path = write_md(&dir, "a.md", "# A\n\nHello\n");
    let db_path = dir.path().join("store.mq-db");

    let mut store = DocumentStore::new();
    store.add_file(&md_path).unwrap();
    store.save(&db_path).unwrap();

    let mut opened = open_for_writes(&db_path);
    opened.vacuum(&db_path).unwrap();

    // `db_path` now names the inode vacuum's rename left behind. A hard
    // link to it must still contend for the writer lock.
    let alias = dir.path().join("alias.mq-db");
    std::fs::hard_link(&db_path, &alias).unwrap();
    let err = Storage::open(&alias)
        .err()
        .expect("second writer through the post-vacuum hard link must fail");
    assert!(err.to_string().contains("already open for writing"));
}

#[test]
fn rewriting_a_store_whose_blocks_are_not_loaded_keeps_them() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("s.mq-db");
    let copy = dir.path().join("copy.mq-db");
    let mut s = DocumentStore::new();
    s.add_str("# A\n\nalpha\n").unwrap();
    s.save(&db).unwrap();
    let contents = |path: &std::path::Path| -> Vec<String> {
        let s = DocumentStore::load(path).unwrap();
        s.documents()[0]
            .blocks
            .iter()
            .map(|b| b.content.to_string())
            .collect()
    };

    let mut s = DocumentStore::open(&db).unwrap();
    s.save(&copy).unwrap();
    assert_eq!(contents(&copy), ["A", "alpha"]);
    s.vacuum(&db).unwrap();
    assert_eq!(contents(&db), ["A", "alpha"]);
}

#[test]
fn a_document_with_deeply_nested_properties_stays_usable() {
    use crate::block::PropertyValue;
    use crate::sql::SqlEngine;

    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("s.mq-db");
            let mut store = DocumentStore::new();
            store.add_str("text").unwrap();
            let deep = (0..1024).fold(PropertyValue::Null, |v, _| PropertyValue::Array(vec![v]));
            Arc::make_mut(&mut store.docs.documents[0]).blocks[0]
                .properties
                .set("deep", deep);
            store.save(&db).unwrap();

            let mut store = DocumentStore::open(&db).unwrap();
            store.load_all_blocks().unwrap();
            let engine = SqlEngine::new(&store).unwrap();
            let out = engine.execute("SELECT properties FROM blocks").unwrap();
            assert!(out.text_rows()[0][0].contains("[[[["));
            drop(engine);
            store.vacuum(&db).unwrap();
        })
        .unwrap()
        .join()
        .unwrap();
}
