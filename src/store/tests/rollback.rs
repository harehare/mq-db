use crate::store::*;

#[test]
fn failed_append_publish_restores_page_pointers() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("store.mq-db");
    let mut store = DocumentStore::new();
    store.register_table(
        "t",
        vec!["x".to_string()],
        vec![vec!["a".to_string()], vec!["b".to_string()]],
    );
    store.save(&db_path).unwrap();
    let store = DocumentStore::open(&db_path).unwrap();
    let before = {
        let g = store.custom_tables.read().unwrap();
        (g["t"].first_row_page, g["t"].last_row_page)
    };
    let segments_before = store.custom_tables.read().unwrap()["t"].segments.clone();

    store
        .storage
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .force_publish_failure_for_test();
    store
        .custom_tables
        .write()
        .unwrap()
        .get_mut("t")
        .unwrap()
        .rows
        .push(vec!["c".to_string()]);
    assert!(store.append_table_rows_to_storage("t", &[], 0).is_err());
    store.rollback_appended_rows("t", 1);
    store
        .storage
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .restore_publish_for_test();

    {
        let g = store.custom_tables.read().unwrap();
        assert_eq!((g["t"].first_row_page, g["t"].last_row_page), before);
        assert_eq!(g["t"].segments, segments_before);
    }
    store.flush_catalog_to_storage().unwrap();
    drop(store);
    let reopened = DocumentStore::open(&db_path).unwrap();
    assert_eq!(
        reopened.custom_tables.read().unwrap()["t"].rows,
        vec![vec!["a".to_string()], vec!["b".to_string()]]
    );
}

#[test]
fn rollback_appended_rows_truncates_the_tail() {
    let store = DocumentStore::new();
    store.custom_tables.write().unwrap().insert(
        "t".to_string(),
        CustomTableState {
            columns: vec!["x".to_string()],
            rows: vec![
                vec!["a".to_string()],
                vec!["b".to_string()],
                vec!["c".to_string()],
            ],
            first_row_page: 0,
            last_row_page: 0,
            segments: vec![],
            not_null: vec![],
            unique: vec![],
        },
    );

    store.rollback_appended_rows("t", 2);

    let rows = store.custom_tables.read().unwrap()["t"].rows.clone();
    assert_eq!(rows, vec![vec!["a".to_string()]]);
}

#[test]
fn rollback_appended_rows_ignores_unknown_table_and_zero_count() {
    let store = DocumentStore::new();
    store.rollback_appended_rows("missing", 3);
    store.rollback_appended_rows("missing", 0);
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
    assert_eq!(store.custom_tables.read().unwrap()["t"].rows.len(), 2);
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
        reopened.custom_tables.read().unwrap()["t"].rows,
        [["a"], ["b"]]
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
    assert_eq!(store.custom_tables.read().unwrap()["t"].rows, [["b"]]);
    assert!(
        DocumentStore::open(&db).is_err(),
        "the writer lock is held again"
    );
}
