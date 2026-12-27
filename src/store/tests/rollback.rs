use crate::store::*;

#[test]
fn a_failed_append_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("store.mq-db");
    let mut store = DocumentStore::new();
    store
        .register_table(
            "t",
            vec!["x".to_string()],
            vec![vec!["a".to_string()], vec!["b".to_string()]],
        )
        .unwrap();
    store.save(&db_path).unwrap();
    let store = DocumentStore::open(&db_path).unwrap();
    let engine = crate::SqlEngine::new(&store).unwrap();
    let before = store.committed();
    let with_storage = |f: fn(&mut Storage)| f(store.storage.lock().unwrap().as_mut().unwrap());

    with_storage(Storage::force_publish_failure_for_test);
    assert!(engine.execute("INSERT INTO t VALUES ('c')").is_err());
    with_storage(Storage::restore_publish_for_test);

    assert!(Arc::ptr_eq(&before, &store.committed()));
    engine.execute("INSERT INTO t VALUES ('d')").unwrap();
    drop(engine);
    drop(store);
    let reopened = DocumentStore::open(&db_path).unwrap();
    assert_eq!(
        reopened.committed().tables["t"].rows,
        [
            [Some("a".to_string())],
            [Some("b".to_string())],
            [Some("d".to_string())]
        ]
    );
}

#[test]
fn a_commit_that_reached_the_log_is_not_rolled_back() {
    use crate::sql::ParsedStatement;

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("s.mq-db");
    DocumentStore::new().save(&db).unwrap();
    let mut store = DocumentStore::open(&db).unwrap();
    store.enable_wal().unwrap();
    store.execute_sql_mut("CREATE TABLE t (x TEXT)").unwrap();
    store
        .storage
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .fail_superblock_write_for_test();

    let batch = ["INSERT INTO t VALUES ('a')", "INSERT INTO t VALUES ('b')"]
        .map(|s| ParsedStatement::parse_single(s).unwrap());
    let failed = store.execute_transaction(&batch).unwrap_err();
    assert!(
        matches!(failed.error, MqdbError::CommitUncertain(_)),
        "{failed}"
    );
    let lengths =
        || ["s.mq-db", "s.mq-db.wal"].map(|f| std::fs::metadata(dir.path().join(f)).unwrap().len());
    let before = lengths();
    assert!(store.execute_sql_mut("INSERT INTO t VALUES ('c')").is_err());
    assert!(store.execute_sql_mut("CREATE TABLE u (x TEXT)").is_err());
    assert!(store.execute_transaction(&batch).is_err());
    assert!(store.append_str("# rejected").is_err());
    assert_eq!(lengths(), before);
    assert!(store.vacuum(&db).is_err());
    drop(store);

    let reopened = DocumentStore::open(&db).unwrap();
    assert_eq!(
        reopened.committed().tables["t"].rows,
        [[Some("a".to_string())], [Some("b".to_string())]]
    );
}

#[test]
fn reads_are_refused_after_an_uncertain_commit() {
    use crate::sql::{ParsedStatement, SqlEngine};

    let inserts = ["INSERT INTO t VALUES ('a')", "INSERT INTO t VALUES ('b')"];

    for batched in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("s.mq-db");
        DocumentStore::new().save(&db).unwrap();
        let mut store = DocumentStore::open(&db).unwrap();
        store.execute_sql_mut("CREATE TABLE t (x TEXT)").unwrap();
        store
            .storage
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .fail_superblock_write_for_test();

        let failed = if batched {
            let batch = inserts.map(|s| ParsedStatement::parse_single(s).unwrap());
            store.execute_transaction(&batch).unwrap_err().error
        } else {
            store.execute_sql_mut(inserts[0]).unwrap_err()
        };
        assert!(matches!(failed, MqdbError::CommitUncertain(_)), "{failed}");

        let read = SqlEngine::new(&store).unwrap().execute("SELECT * FROM t");
        assert!(matches!(read, Err(MqdbError::ReopenRequired)), "{read:?}");
        drop(store);

        let reopened = DocumentStore::open(&db).unwrap();
        let read = SqlEngine::new(&reopened)
            .unwrap()
            .execute("SELECT * FROM t")
            .unwrap();
        assert!(read.rows.is_empty(), "{:?}", read.rows);
    }
}

#[test]
fn reopening_clears_an_uncertain_commit_and_can_be_retried() {
    use crate::sql::SqlEngine;

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("s.mq-db");
    let moved = dir.path().join("moved");
    DocumentStore::new().save(&db).unwrap();
    let mut store = DocumentStore::open(&db).unwrap();
    store.execute_sql_mut("CREATE TABLE t (x TEXT)").unwrap();
    assert!(!store.reopen_if_uncertain().unwrap());
    store
        .storage
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .fail_superblock_write_for_test();
    assert!(store.execute_sql_mut("INSERT INTO t VALUES ('a')").is_err());

    std::fs::rename(&db, &moved).unwrap();
    assert!(store.reopen_if_uncertain().is_err());
    let read = SqlEngine::new(&store).unwrap().execute("SELECT * FROM t");
    assert!(matches!(read, Err(MqdbError::ReopenRequired)), "{read:?}");
    std::fs::rename(&moved, &db).unwrap();

    assert!(store.reopen_if_uncertain().unwrap());
    store.execute_sql_mut("INSERT INTO t VALUES ('b')").unwrap();
    assert_eq!(
        store.committed().tables["t"].rows,
        [[Some("b".to_string())]]
    );
    assert!(
        DocumentStore::open(&db).is_err(),
        "the writer lock is held again"
    );
}

#[test]
fn reopening_rewrites_a_commit_whose_sync_failed() {
    use crate::fsio::trace::{self, Op};
    use crate::storage::{FAIL_SETTLE, page::PAGE_SIZE};

    for wal in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("s.mq-db");
        DocumentStore::new().save(&db).unwrap();
        let mut store = DocumentStore::open(&db).unwrap();

        if wal {
            store.enable_wal().unwrap();
        }

        store.execute_sql_mut("CREATE TABLE t (x TEXT)").unwrap();
        store
            .storage
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .fail_superblock_sync_for_test();
        let failed = store.execute_sql_mut("INSERT INTO t VALUES ('a')");
        assert!(matches!(failed, Err(MqdbError::CommitUncertain(_))));

        FAIL_SETTLE.set(true);
        assert!(store.reopen_if_uncertain().is_err());
        assert!(store.needs_reopen());
        FAIL_SETTLE.set(false);

        trace::start();
        assert!(store.reopen_if_uncertain().unwrap());
        let ops = trace::stop();
        let written = ops
            .iter()
            .position(|op| {
                matches!(op, Op::Write { offset, data, .. }
                    if data.len() == PAGE_SIZE
                        && [1, 2].contains(&(*offset / PAGE_SIZE as u64)))
            })
            .expect("superblock rewritten");
        let Op::Write { ino, .. } = ops[written] else {
            unreachable!()
        };
        assert!(
            ops[written..]
                .iter()
                .any(|op| matches!(op, Op::Sync { ino: synced } if *synced == ino)),
            "superblock synced"
        );
        assert_eq!(
            store.committed().tables["t"].rows,
            [[Some("a".to_string())]]
        );
    }
}

#[test]
fn constraints_survive_reopening_whether_or_not_the_commit_applied() {
    for applied in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("s.mq-db");
        DocumentStore::new().save(&db).unwrap();
        let mut store = DocumentStore::open(&db).unwrap();
        for sql in [
            "CREATE TABLE users (id TEXT PRIMARY KEY, a TEXT, b TEXT, UNIQUE (a, b))",
            "INSERT INTO users VALUES ('alice', '1', '2')",
            "CREATE TABLE other (x TEXT)",
        ] {
            store.execute_sql_mut(sql).unwrap();
        }
        {
            let mut guard = store.storage.lock().unwrap();
            let storage = guard.as_mut().unwrap();

            if applied {
                storage.fail_superblock_sync_for_test();
            } else {
                storage.fail_superblock_write_for_test();
            }
        }
        assert!(
            store
                .execute_sql_mut("CREATE TABLE u (y TEXT NOT NULL)")
                .is_err()
        );
        assert!(store.reopen_if_uncertain().unwrap());

        for sql in [
            "INSERT INTO users VALUES ('alice', '3', '4')",
            "INSERT INTO users VALUES ('bob', '1', '2')",
            "INSERT INTO users VALUES (NULL, '5', '6')",
        ] {
            assert!(store.execute_sql_mut(sql).is_err(), "{sql}");
        }
        let tables = &store.committed().tables;
        assert_eq!(tables.contains_key("u"), applied);

        if applied {
            assert_eq!(tables["u"].not_null, [0]);
        }
    }
}

/// A failed sync may drop pages from the cache, so a retry that syncs cleanly
/// would commit pages that never reached the disk.
#[test]
fn a_failed_page_sync_closes_the_store_until_it_is_reopened() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("s.mq-db");
    DocumentStore::new().save(&db).unwrap();
    let mut store = DocumentStore::open(&db).unwrap();
    store.execute_sql_mut("CREATE TABLE t (x TEXT)").unwrap();
    store
        .storage
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .fail_page_sync_for_test();

    let failed = store
        .execute_sql_mut("INSERT INTO t VALUES ('a')")
        .unwrap_err();
    // Not `CommitUncertain`: nothing was published.
    assert!(matches!(failed, MqdbError::Io(_)), "{failed}");
    let retried = store.execute_sql_mut("INSERT INTO t VALUES ('a')");
    assert!(
        matches!(retried, Err(MqdbError::ReopenRequired)),
        "{retried:?}"
    );

    assert!(store.reopen_if_uncertain().unwrap());
    store.execute_sql_mut("INSERT INTO t VALUES ('b')").unwrap();
    drop(store);
    let reopened = DocumentStore::open(&db).unwrap();
    assert_eq!(
        reopened.committed().tables["t"].rows,
        [[Some("b".to_string())]]
    );
}

/// A failed shared page can take earlier documents of the batch with it, so
/// nothing from that batch may be committed.
#[rstest::rstest]
fn a_failed_record_page_commits_nothing(#[values(0, 1, 2, 3)] ok: u32) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("s.mq-db");
    let (small, large) = (dir.path().join("a.md"), dir.path().join("b.md"));
    std::fs::write(&small, "# A\n").unwrap();
    std::fs::write(&large, "word ".repeat(4000)).unwrap();
    DocumentStore::new().save(&db).unwrap();
    let mut store = DocumentStore::open(&db).unwrap();
    store
        .storage
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .fail_record_io_for_test(ok);

    let result = store.reindex_paths(&[small, large], false);

    assert!(
        matches!(result, Err(MqdbError::ReopenRequired)),
        "{result:?}"
    );
    assert!(store.reopen_if_uncertain().unwrap());
    assert!(store.documents.is_empty());
    let problems = crate::storage::integrity::inspect(&db).unwrap().problems;
    assert!(problems.is_empty(), "{problems:?}");
}
