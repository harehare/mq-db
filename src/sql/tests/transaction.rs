use super::*;
use crate::sql::ParsedStatement;

#[test]
fn rollback_does_not_delete_a_table_committed_by_another_session_mid_transaction() {
    let store = DocumentStore::new();
    let began = std::sync::Barrier::new(2);
    let committed = std::sync::Barrier::new(2);

    std::thread::scope(|scope| {
        let engine_a_handle = scope.spawn(|| {
            let engine_a = SqlEngine::new(&store).unwrap();
            engine_a.execute("BEGIN").unwrap();
            began.wait();
            // Wait for the other session's CREATE TABLE to land before
            // rolling back.
            committed.wait();
            engine_a.execute("ROLLBACK").unwrap_err()
        });
        let engine_b_handle = scope.spawn(|| {
            began.wait();
            let engine_b = SqlEngine::new(&store).unwrap();
            engine_b.execute("CREATE TABLE audit (id TEXT)").unwrap();
            committed.wait();
        });
        let err = engine_a_handle.join().unwrap();
        engine_b_handle.join().unwrap();
        assert!(
            err.to_string().contains("another session"),
            "unexpected error: {err}"
        );
    });

    // The concurrently committed table must survive the rollback.
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine.execute("SHOW TABLES").unwrap();
    assert!(
        out.text_rows().iter().any(|r| r[0] == "audit"),
        "table 'audit' was deleted by an unrelated transaction's rollback"
    );
}

#[test]
fn rollback_ignores_noop_ddl_from_another_session() {
    let store = DocumentStore::new();
    let engine_a = SqlEngine::new(&store).unwrap();
    let engine_b = SqlEngine::new(&store).unwrap();
    engine_a.execute("CREATE TABLE notes (id TEXT)").unwrap();

    engine_a.execute("BEGIN").unwrap();
    engine_a.execute("INSERT INTO notes VALUES ('1')").unwrap();
    engine_b.execute("DROP TABLE IF EXISTS missing").unwrap();
    engine_b.execute("DROP VIEW IF EXISTS missing").unwrap();
    engine_b
        .execute("CREATE TABLE IF NOT EXISTS notes (id TEXT)")
        .unwrap();
    engine_b
        .execute("INSERT INTO notes SELECT * FROM notes WHERE 1 = 0")
        .unwrap();
    engine_a.execute("ROLLBACK").unwrap();

    assert_eq!(
        engine_a
            .execute("SELECT * FROM notes")
            .unwrap()
            .text_rows()
            .len(),
        0
    );
}

#[test]
fn rollback_does_not_delete_a_commit_from_another_engine_on_the_same_thread() {
    let store = DocumentStore::new();
    let engine_a = SqlEngine::new(&store).unwrap();
    let engine_b = SqlEngine::new(&store).unwrap();

    engine_a.execute("BEGIN").unwrap();
    engine_b.execute("CREATE TABLE audit (id TEXT)").unwrap();
    let err = engine_a.execute("ROLLBACK").unwrap_err();
    assert!(
        err.to_string().contains("another session"),
        "unexpected error: {err}"
    );

    let out = engine_a.execute("SHOW TABLES").unwrap();
    assert!(out.text_rows().iter().any(|r| r[0] == "audit"));
}

#[test]
fn rollback_works_across_execute_sql_mut_calls() {
    let mut store = DocumentStore::new();
    store.execute_sql_mut("BEGIN").unwrap();
    store.execute_sql_mut("CREATE TABLE t (x TEXT)").unwrap();
    store.execute_sql_mut("ROLLBACK").unwrap();

    let out = SqlEngine::new(&store)
        .unwrap()
        .execute("SHOW TABLES")
        .unwrap();
    assert!(
        out.text_rows().iter().all(|r| r[0] != "t"),
        "table 't' survived rollback"
    );
}

#[test]
fn rollback_works_across_engines_sharing_a_session() {
    let store = DocumentStore::new();
    let session = DocumentStore::new_session_id();
    let run = |sql: &str| {
        SqlEngine::with_session(&store, session)
            .unwrap()
            .execute(sql)
    };
    run("BEGIN").unwrap();
    run("CREATE TABLE t (x TEXT)").unwrap();
    run("ROLLBACK").unwrap();

    let out = SqlEngine::new(&store)
        .unwrap()
        .execute("SHOW TABLES")
        .unwrap();
    assert!(
        out.text_rows().iter().all(|r| r[0] != "t"),
        "table 't' survived rollback"
    );
}

#[test]
fn test_transaction_rolls_back_custom_table() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE TABLE notes (id TEXT)").unwrap();
    engine.execute("BEGIN").unwrap();
    engine.execute("INSERT INTO notes VALUES ('1')").unwrap();
    assert_eq!(
        engine
            .execute("SELECT * FROM notes")
            .unwrap()
            .text_rows()
            .len(),
        1
    );
    engine.execute("ROLLBACK").unwrap();
    assert_eq!(
        engine
            .execute("SELECT * FROM notes")
            .unwrap()
            .text_rows()
            .len(),
        0
    );
}

#[test]
fn test_transaction_commit_keeps_changes() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE TABLE notes (id TEXT)").unwrap();
    engine.execute("BEGIN").unwrap();
    engine.execute("INSERT INTO notes VALUES ('1')").unwrap();
    engine.execute("COMMIT").unwrap();
    assert_eq!(
        engine
            .execute("SELECT * FROM notes")
            .unwrap()
            .text_rows()
            .len(),
        1
    );
    let err = engine.execute("COMMIT").unwrap_err();
    assert!(err.to_string().contains("no transaction"));
}

#[test]
fn test_transaction_nested_begin_errors() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("BEGIN").unwrap();
    let err = engine.execute("BEGIN").unwrap_err();
    assert!(err.to_string().contains("already in progress"));
    engine.execute("ROLLBACK").unwrap();
}

#[test]
fn test_transaction_rollback_without_begin_errors() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let err = engine.execute("ROLLBACK").unwrap_err();
    assert!(err.to_string().contains("no transaction"));
}

#[test]
fn test_sql_update_delete_roll_back_with_transaction() {
    let store = people_engine_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("BEGIN").unwrap();
    engine.execute("DELETE FROM p WHERE id = 1").unwrap();
    engine
        .execute("UPDATE p SET name = 'zz' WHERE id = 2")
        .unwrap();
    assert_eq!(names(&store), vec!["zz", "cy"]);
    engine.execute("ROLLBACK").unwrap();
    assert_eq!(names(&store), vec!["ann", "bob", "cy"]);
}

fn on_disk_tables(path: &std::path::Path) -> Vec<String> {
    let store = DocumentStore::load(path).unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("SHOW TABLES")
        .unwrap()
        .text_rows()
        .into_iter()
        .map(|r| r[0].clone())
        .collect()
}

fn on_disk_count(path: &std::path::Path, table: &str) -> String {
    let store = DocumentStore::load(path).unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute(&format!("SELECT count(*) FROM {table}"))
        .unwrap()
        .text_rows()[0][0]
        .clone()
}

fn empty_store_file() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.mq-db");
    DocumentStore::new().save(&path).unwrap();
    (dir, path)
}

#[test]
fn uncommitted_transaction_never_reaches_the_file() {
    let (_dir, path) = empty_store_file();
    let store = DocumentStore::open(&path).unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("BEGIN").unwrap();
    engine.execute("CREATE TABLE t (x INT)").unwrap();
    engine.execute("INSERT INTO t VALUES (1)").unwrap();
    assert!(!on_disk_tables(&path).contains(&"t".to_string()));
    // Exit without COMMIT.
    drop(engine);
    drop(store);
    assert!(!on_disk_tables(&path).contains(&"t".to_string()));
}

#[test]
fn committed_transaction_is_published_at_commit() {
    let (_dir, path) = empty_store_file();
    let store = DocumentStore::open(&path).unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("BEGIN").unwrap();
    engine.execute("CREATE TABLE t (x INT)").unwrap();
    engine.execute("INSERT INTO t VALUES (1)").unwrap();
    engine.execute("INSERT INTO t VALUES (2)").unwrap();
    engine.execute("UPDATE t SET x = 3 WHERE x = 1").unwrap();
    engine.execute("COMMIT").unwrap();
    assert_eq!(on_disk_count(&path, "t"), "2");
    drop(engine);
    drop(store);
    let reopened = DocumentStore::open(&path).unwrap();
    let out = SqlEngine::new(&reopened)
        .unwrap()
        .execute("SELECT x FROM t ORDER BY x")
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![vec!["2".to_string()], vec!["3".to_string()]]
    );
}

#[test]
fn rollback_leaves_file_unchanged_and_later_commits_still_land() {
    let (_dir, path) = empty_store_file();
    let store = DocumentStore::open(&path).unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE TABLE t (x INT)").unwrap();
    engine.execute("INSERT INTO t VALUES (1)").unwrap();
    engine.execute("BEGIN").unwrap();
    engine.execute("INSERT INTO t VALUES (2)").unwrap();
    engine.execute("DELETE FROM t WHERE x = 1").unwrap();
    engine.execute("CREATE TABLE u (y INT)").unwrap();
    engine.execute("ROLLBACK").unwrap();
    assert_eq!(on_disk_count(&path, "t"), "1");
    assert!(!on_disk_tables(&path).contains(&"u".to_string()));

    engine.execute("INSERT INTO t VALUES (5)").unwrap();
    drop(engine);
    drop(store);
    let reopened = DocumentStore::open(&path).unwrap();
    let out = SqlEngine::new(&reopened)
        .unwrap()
        .execute("SELECT x FROM t ORDER BY x")
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![vec!["1".to_string()], vec!["5".to_string()]]
    );
}

#[test]
fn another_sessions_commit_is_durable_while_a_transaction_is_open() {
    let (_dir, path) = empty_store_file();
    let store = DocumentStore::open(&path).unwrap();
    let engine_a = SqlEngine::new(&store).unwrap();
    let engine_b = SqlEngine::new(&store).unwrap();
    engine_a.execute("BEGIN").unwrap();
    engine_b.execute("CREATE TABLE audit (id TEXT)").unwrap();
    assert!(on_disk_tables(&path).contains(&"audit".to_string()));
    engine_a.execute("ROLLBACK").unwrap_err();
}

fn parsed(statements: &[&str]) -> Vec<ParsedStatement> {
    statements
        .iter()
        .map(|s| ParsedStatement::parse(s).unwrap())
        .collect()
}

#[test]
fn a_transaction_applies_every_statement_or_none() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("s.mq-db");
    DocumentStore::new().save(&db).unwrap();
    let mut store = DocumentStore::open(&db).unwrap();
    store
        .execute_transaction(&parsed(&[
            "CREATE TABLE t (id TEXT, emb TEXT)",
            "INSERT INTO t VALUES ('1', '[1,0]')",
            "CREATE INDEX i ON t USING hnsw (emb)",
        ]))
        .unwrap();

    let failed = store
        .execute_transaction(&parsed(&[
            "INSERT INTO t VALUES ('2', '[0,1]')",
            "CREATE VIEW v AS SELECT * FROM t",
            "DELETE FROM t WHERE id = '1'",
            "SELECT * FROM missing",
        ]))
        .unwrap_err();
    assert_eq!(failed.statement, Some(3), "{failed}");

    let ids = |s: &DocumentStore| {
        SqlEngine::new(s)
            .unwrap()
            .execute("SELECT id FROM t")
            .unwrap()
            .text_rows()
    };
    assert_eq!(ids(&store), [["1"]]);
    assert!(
        SqlEngine::new(&store)
            .unwrap()
            .execute("SELECT * FROM v")
            .is_err()
    );
    assert!(store.find_vector_index("t", "emb").is_some());
    let reopened = DocumentStore::load(&db).unwrap();
    assert_eq!(ids(&reopened), [["1"]]);
    assert!(crate::backup::check(&db).ok);

    // Nothing is left open.
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("BEGIN").unwrap();
}

#[rstest::rstest]
#[case("BEGIN")]
#[case("COMMIT")]
#[case("ROLLBACK")]
#[case("ATTACH DATABASE 'x.mq-db' AS x")]
#[case("DETACH x")]
#[case("PRAGMA integrity_check")]
#[case("COPY (SELECT 1) TO 'x.csv'")]
#[case("UPDATE blocks SET content = 'x'")]
fn a_transaction_refuses_what_it_cannot_undo(#[case] sql: &str) {
    let mut store = DocumentStore::new();
    let refused = store
        .execute_transaction(&parsed(&["CREATE TABLE t (a TEXT)", sql]))
        .unwrap_err();
    assert_eq!(refused.statement, Some(1));
    assert!(
        SqlEngine::new(&store)
            .unwrap()
            .execute("SELECT * FROM t")
            .is_err()
    );
}

#[test]
fn a_cancelled_transaction_commits_nothing() {
    let mut store = DocumentStore::new();
    assert!(
        store
            .execute_transaction_bounded(
                &parsed(&["CREATE TABLE t (a TEXT)"]),
                Default::default(),
                std::sync::Arc::new(true.into()),
            )
            .is_err()
    );
    assert!(
        SqlEngine::new(&store)
            .unwrap()
            .execute("SELECT * FROM t")
            .is_err()
    );
}

#[test]
fn a_bounded_transaction_cannot_read_files_through_a_view() {
    let dir = tempfile::tempdir().unwrap();
    let csv = dir.path().join("secret.csv");
    std::fs::write(&csv, "a\nsecret\n").unwrap();
    let mut store = DocumentStore::new();
    let view = format!(
        "CREATE VIEW v AS SELECT * FROM read_csv('{}')",
        csv.display()
    );
    store.execute_transaction(&parsed(&[&view])).unwrap();

    let refused = store
        .execute_transaction_bounded(
            &parsed(&["SELECT * FROM v"]),
            Default::default(),
            Default::default(),
        )
        .unwrap_err();
    assert!(refused.to_string().contains("file access"), "{refused}");
}
