use std::time::Duration;

use crate::{DocumentStore, MqdbError, OpenOptions, ParsedStatement, SqlEngine, Value};

fn saved(dir: &tempfile::TempDir) -> std::path::PathBuf {
    let db = dir.path().join("s.mq-db");
    let mut store = DocumentStore::new();
    store.add_str("# A\n\nbody\n").unwrap();
    store.save(&db).unwrap();
    db
}

fn contents(store: &DocumentStore) -> Result<Vec<(String,)>, MqdbError> {
    SqlEngine::new(store)?
        .execute("SELECT content FROM blocks ORDER BY pre")?
        .rows_as()
}

#[test]
fn an_opened_store_is_queryable() {
    let dir = tempfile::tempdir().unwrap();
    let store = DocumentStore::open(saved(&dir)).unwrap();

    assert_eq!(contents(&store).unwrap().len(), 2);
}

#[test]
fn a_query_over_unloaded_blocks_fails() {
    let dir = tempfile::tempdir().unwrap();
    let store = DocumentStore::load_catalog_only(saved(&dir)).unwrap();

    assert!(matches!(contents(&store), Err(MqdbError::Storage(_))));
}

#[test]
fn a_held_lock_is_reported_and_waited_for() {
    let dir = tempfile::tempdir().unwrap();
    let db = saved(&dir);
    let holder = DocumentStore::open(&db).unwrap();

    assert!(matches!(
        DocumentStore::open(&db),
        Err(MqdbError::Locked { .. })
    ));

    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(500));
        drop(holder);
    });
    OpenOptions::new()
        .busy_timeout(Duration::from_secs(30))
        .open(&db)
        .unwrap();
    release.join().unwrap();
}

#[test]
fn a_transaction_commits_or_rolls_back_as_a_whole() {
    let mut store = DocumentStore::new();
    store
        .execute_sql_mut("CREATE TABLE t (n INTEGER UNIQUE)")
        .unwrap();
    let insert = ParsedStatement::parse("INSERT INTO t VALUES ($1)").unwrap();

    store
        .transaction(|tx| {
            tx.execute_parsed(&insert.bind_values(&[Value::from(1)])?)?;
            Ok::<_, MqdbError>(())
        })
        .unwrap();

    let failed = store.transaction(|tx| {
        tx.execute("INSERT INTO t VALUES (2)")?;
        tx.execute("INSERT INTO t VALUES (1)")
    });
    assert!(matches!(failed, Err(MqdbError::Constraint(_))));

    let refused = store.transaction(|tx| tx.execute("COMMIT"));
    assert!(matches!(refused, Err(MqdbError::SqlExec(_))));

    let out = SqlEngine::new(&store)
        .unwrap()
        .execute("SELECT n FROM t")
        .unwrap();
    assert_eq!(out.rows_as::<(i64,)>().unwrap(), [(1,)]);
    assert!(out.rows_as::<(i64, i64)>().is_err());
    assert!(out.rows_as::<(String,)>().is_err());
}

#[test]
fn a_loaded_store_refuses_changes_until_copied() {
    let dir = tempfile::tempdir().unwrap();
    let db = saved(&dir);
    let loaded = DocumentStore::load(&db).unwrap();

    for sql in ["CREATE TABLE t (a TEXT)", "BEGIN"] {
        let refused = SqlEngine::new(&loaded).unwrap().execute(sql);
        assert!(
            matches!(refused, Err(MqdbError::ReadOnly)),
            "{sql}: {refused:?}"
        );
    }
    SqlEngine::new(&loaded)
        .unwrap()
        .execute("BEGIN READ ONLY")
        .unwrap();

    let mut copy = loaded.into_in_memory().unwrap();
    copy.execute_sql_mut("CREATE TABLE t (a TEXT)").unwrap();

    let catalog = DocumentStore::load_catalog_only(&db).unwrap();
    assert!(catalog.into_in_memory().is_err());
}
