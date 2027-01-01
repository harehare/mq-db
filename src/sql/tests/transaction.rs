use super::*;
use crate::MqdbError;
use crate::sql::{ParsedStatement, QueryLimits};
use std::time::{Duration, Instant};

fn column(engine: &SqlEngine, sql: &str) -> Vec<String> {
    let out = engine.execute(sql).unwrap();
    out.text_rows().into_iter().map(|r| r[0].clone()).collect()
}

#[rstest::rstest]
#[case::update("UPDATE t SET x = 9 WHERE x = 1", 1, 0)]
#[case::update_returning("UPDATE t SET x = x + 10 RETURNING x", 2, 3)]
#[case::insert("INSERT INTO t VALUES (3), (4)", 2, 1)]
#[case::delete("DELETE FROM t WHERE x = 7", 0, 1)]
#[case::select("SELECT x FROM t WHERE x > 0", 2, 1)]
#[case::select_one_number("SELECT count(*) FROM t", 1, 2)]
fn a_transaction_is_undone_unless_the_expected_rows_are_met(
    #[case] sql: &str,
    #[case] met: usize,
    #[case] unmet: usize,
) {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE TABLE t (x INT)").unwrap();
    engine.execute("CREATE TABLE done (n INT)").unwrap();
    engine.execute("INSERT INTO t VALUES (1), (2)").unwrap();
    let run = |n: usize| {
        engine.execute_transaction(&[
            ParsedStatement::parse("INSERT INTO done VALUES (1)").unwrap(),
            ParsedStatement::parse(sql).unwrap().expect_rows(n).unwrap(),
        ])
    };

    let failed = run(unmet).unwrap_err();
    assert_eq!(failed.statement, Some(1));
    assert!(matches!(
        failed.error,
        MqdbError::UnexpectedRows { expected, actual } if (expected, actual) == (unmet, met)
    ));
    assert_eq!(column(&engine, "SELECT x FROM t ORDER BY x"), ["1", "2"]);
    assert_eq!(column(&engine, "SELECT count(*) FROM done"), ["0"]);

    run(met).unwrap();
    assert_eq!(column(&engine, "SELECT count(*) FROM done"), ["1"]);
}

#[rstest::rstest]
fn a_row_count_is_refused_for_other_statements(
    #[values("CREATE TABLE t (x INT)", "SHOW TABLES", "EXPLAIN SELECT 1")] sql: &str,
) {
    assert!(ParsedStatement::parse(sql).unwrap().expect_rows(1).is_err());
}

#[rstest::rstest]
#[case("CREATE TABLE audit (id TEXT)")]
#[case("CREATE TABLE audit AS SELECT * FROM t")]
#[case("CREATE TABLE IF NOT EXISTS t (x INT)")]
#[case("CREATE VIEW w AS SELECT * FROM t")]
#[case("INSERT INTO t VALUES (9, '[1,0]')")]
#[case("UPDATE t SET x = 9")]
#[case("DELETE FROM t")]
#[case("DROP TABLE t")]
#[case("DROP VIEW v")]
#[case("CREATE INDEX j ON t USING hnsw (e)")]
#[case("DROP INDEX i")]
#[case("BEGIN")]
fn a_change_by_another_session_is_busy_until_the_transaction_ends(#[case] sql: &str) {
    let (_dir, path) = empty_store_file();
    let store = DocumentStore::open(&path).unwrap();
    let a = SqlEngine::new(&store).unwrap();
    let b = SqlEngine::new(&store).unwrap();
    a.execute("CREATE TABLE t (x INT, e TEXT)").unwrap();
    a.execute("INSERT INTO t VALUES (1, '[1,0]')").unwrap();
    a.execute("CREATE VIEW v AS SELECT * FROM t").unwrap();
    a.execute("CREATE INDEX i ON t USING hnsw (e)").unwrap();

    a.execute("BEGIN").unwrap();
    a.execute("UPDATE t SET x = 2").unwrap();
    assert!(matches!(b.execute(sql), Err(MqdbError::Busy)));
    // The refused change published nothing of the open transaction.
    let on_disk = DocumentStore::load(&path).unwrap();
    assert_eq!(
        column(&SqlEngine::new(&on_disk).unwrap(), "SELECT x FROM t"),
        ["1"]
    );
    a.execute("ROLLBACK").unwrap();
    assert_eq!(column(&a, "SELECT x FROM t"), ["1"]);

    b.execute(sql).unwrap();
}

#[test]
fn uncommitted_changes_are_visible_to_their_session_only() {
    let (dir, path) = empty_store_file();
    let store = DocumentStore::open(&path).unwrap();
    let a = SqlEngine::new(&store).unwrap();
    let b = SqlEngine::new(&store).unwrap();
    let count = "SELECT count(*) FROM t";
    a.execute("CREATE TABLE t (x INT, e TEXT)").unwrap();
    a.execute("INSERT INTO t VALUES (1, '[1,0]')").unwrap();

    a.execute("BEGIN").unwrap();
    a.execute("INSERT INTO t VALUES (2, '[0,1]')").unwrap();
    a.execute("CREATE TABLE u (y INT)").unwrap();
    a.execute("CREATE VIEW v AS SELECT * FROM t").unwrap();
    a.execute("CREATE INDEX i ON t USING hnsw (e)").unwrap();
    assert_eq!(column(&a, count), ["2"]);
    assert_eq!(column(&a, "SELECT count(*) FROM v"), ["2"]);
    assert_eq!(column(&a, "SHOW INDEXES"), ["i"]);

    let later = SqlEngine::new(&store).unwrap();

    for other in [&b, &later] {
        assert_eq!(column(other, count), ["1"]);
        assert!(other.execute("SELECT * FROM u").is_err());
        assert!(other.execute("SELECT * FROM v").is_err());
        assert!(column(other, "SHOW INDEXES").is_empty());
        let nearest = "SELECT x FROM vector_search('t', 'e', '[0,1]', 5)";
        assert_eq!(column(other, nearest), ["1"]);
    }

    let copy = dir.path().join("copy.mq-db");
    store.save(&copy).unwrap();
    assert_eq!(on_disk_count(&copy, "t"), "1");

    a.execute("COMMIT").unwrap();
    assert_eq!(column(&b, count), ["2"]);
    assert_eq!(column(&b, "SELECT count(*) FROM v"), ["2"]);
    assert_eq!(column(&b, "SHOW INDEXES"), ["i"]);
}

#[test]
fn a_statement_reads_one_version_while_another_session_commits() {
    let store = DocumentStore::new();
    let setup = SqlEngine::new(&store).unwrap();

    for t in ["a", "b"] {
        setup.execute(&format!("CREATE TABLE {t} (n INT)")).unwrap();
        setup
            .execute(&format!("INSERT INTO {t} VALUES (0)"))
            .unwrap();
    }

    let done = std::sync::atomic::AtomicBool::new(false);
    let start = std::sync::Barrier::new(2);

    std::thread::scope(|scope| {
        scope.spawn(|| {
            let writer = SqlEngine::new(&store).unwrap();
            start.wait();

            for _ in 0..500 {
                for sql in [
                    "BEGIN",
                    "UPDATE a SET n = n + 1",
                    "UPDATE b SET n = n + 1",
                    "COMMIT",
                ] {
                    writer.execute(sql).unwrap();
                }
            }

            done.store(true, std::sync::atomic::Ordering::Relaxed);
        });

        let reader = SqlEngine::new(&store).unwrap();
        start.wait();

        while !done.load(std::sync::atomic::Ordering::Relaxed) {
            let gap = column(&reader, "SELECT (SELECT n FROM a) - (SELECT n FROM b)");
            assert_eq!(gap, ["0"]);
        }
    });

    assert_eq!(column(&setup, "SELECT n FROM b"), ["500"]);
}

#[test]
fn write_back_subqueries_see_their_own_transaction() {
    let dir = tempfile::tempdir().unwrap();
    let md = dir.path().join("a.md");
    std::fs::write(&md, "# One\n\ntext\n").unwrap();
    let mut store = DocumentStore::new();
    store.add_file(&md).unwrap();
    store.execute_sql_mut("BEGIN").unwrap();
    store.execute_sql_mut("CREATE TABLE pick (c TEXT)").unwrap();
    store
        .execute_sql_mut("INSERT INTO pick VALUES ('One')")
        .unwrap();
    store
        .execute_sql_mut("UPDATE blocks SET content = 'Two' WHERE content IN (SELECT c FROM pick)")
        .unwrap();
    store.execute_sql_mut("COMMIT").unwrap();
    assert_eq!(std::fs::read_to_string(&md).unwrap(), "# Two\n\ntext\n");
}

#[test]
fn only_the_session_that_began_a_transaction_can_end_it() {
    let store = DocumentStore::new();
    let a = SqlEngine::new(&store).unwrap();
    let b = SqlEngine::new(&store).unwrap();
    a.execute("CREATE TABLE t (x INT)").unwrap();
    a.execute("BEGIN").unwrap();
    a.execute("INSERT INTO t VALUES (1)").unwrap();

    for sql in ["COMMIT", "ROLLBACK"] {
        let err = b.execute(sql).unwrap_err();
        assert!(err.to_string().contains("no transaction"), "{err}");
    }

    assert_eq!(column(&a, "SELECT x FROM t"), ["1"]);
    a.execute("ROLLBACK").unwrap();
    assert!(column(&a, "SELECT x FROM t").is_empty());
}

#[test]
fn a_transaction_left_by_a_dropped_engine_is_rolled_back() {
    let (_dir, path) = empty_store_file();
    let store = DocumentStore::open(&path).unwrap();
    // Built before the transaction is abandoned.
    let b = SqlEngine::new(&store).unwrap();
    b.execute("CREATE TABLE t (x INT)").unwrap();

    for new_engine in [false, true] {
        let a = SqlEngine::new(&store).unwrap();
        a.execute("BEGIN").unwrap();
        a.execute("INSERT INTO t VALUES (1)").unwrap();
        drop(a);

        if new_engine {
            let c = SqlEngine::new(&store).unwrap();
            assert!(column(&c, "SELECT x FROM t").is_empty());
        } else {
            b.execute("CREATE TABLE u (y INT)").unwrap();
            assert!(column(&b, "SELECT x FROM t").is_empty());
        }
    }

    assert_eq!(on_disk_count(&path, "t"), "0");
}

#[test]
fn document_changes_are_busy_during_another_sessions_transaction() {
    let (dir, path) = empty_store_file();
    let md = dir.path().join("a.md");
    std::fs::write(&md, "# One\n").unwrap();
    let mut store = DocumentStore::open(&path).unwrap();
    store.append_file(&md).unwrap();
    let session = DocumentStore::new_session_id();
    let run = |store: &DocumentStore, sql: &str| {
        SqlEngine::with_session(store, session)
            .unwrap()
            .execute(sql)
            .unwrap();
    };
    run(&store, "BEGIN");
    run(&store, "CREATE TABLE t (x INT)");

    let edit = "UPDATE blocks SET content = 'Two'";
    let new = std::path::Path::new("b.md");
    assert!(matches!(store.execute_sql_mut(edit), Err(MqdbError::Busy)));
    assert_eq!(std::fs::read_to_string(&md).unwrap(), "# One\n");
    assert!(matches!(
        store.upsert_document(new, "# B\n"),
        Err(MqdbError::Busy)
    ));
    assert!(matches!(store.remove_document(&md), Err(MqdbError::Busy)));
    assert!(store.vacuum(&path).is_err());
    assert_eq!(store.documents().len(), 1);
    assert!(!on_disk_tables(&path).contains(&"t".to_string()));

    run(&store, "COMMIT");
    assert!(on_disk_tables(&path).contains(&"t".to_string()));
    store.execute_sql_mut(edit).unwrap();
    assert_eq!(std::fs::read_to_string(&md).unwrap(), "# Two\n");
    store.upsert_document(new, "# B\n").unwrap();
    store.vacuum(&path).unwrap();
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
    assert_eq!(
        column(&engine, "SELECT name FROM p ORDER BY id"),
        ["zz", "cy"]
    );
    assert_eq!(names(&store), vec!["ann", "bob", "cy"]);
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

pub(super) fn empty_store_file() -> (tempfile::TempDir, std::path::PathBuf) {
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

#[test]
fn reads_do_not_wait_for_a_write_to_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.mq-db");
    DocumentStore::new().save(&path).unwrap();
    let store = DocumentStore::open(&path).unwrap();
    SqlEngine::new(&store)
        .unwrap()
        .execute("CREATE TABLE t (n INT)")
        .unwrap();

    std::thread::scope(|scope| {
        let writing = store.storage.lock().unwrap();
        let (done, finished) = std::sync::mpsc::channel();
        scope.spawn(|| {
            let done = done;
            let out = SqlEngine::new(&store).unwrap().execute("SELECT * FROM t");
            done.send(out.is_ok()).unwrap();
        });
        let read = finished.recv_timeout(std::time::Duration::from_secs(10));

        drop(writing);
        assert_eq!(read, Ok(true));
    });
}

#[test]
fn rolling_back_to_a_savepoint_undoes_only_what_came_after_it() {
    let (_dir, path) = empty_store_file();
    let store = DocumentStore::open(&path).unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let run = |statements: &[&str]| {
        for sql in statements {
            engine.execute(sql).unwrap();
        }
    };
    let rows = || column(&engine, "SELECT n FROM t ORDER BY n");
    run(&["CREATE TABLE t (n INT, e TEXT)", "BEGIN"]);
    run(&["INSERT INTO t VALUES (1, '[1,0]')", "SAVEPOINT a"]);
    run(&["INSERT INTO t VALUES (2, '[0,1]')", "SAVEPOINT b"]);
    run(&[
        "CREATE VIEW v AS SELECT 1",
        "CREATE INDEX i ON t USING hnsw (e)",
    ]);
    run(&["DELETE FROM t", "ROLLBACK TO SAVEPOINT B"]);
    assert_eq!(rows(), ["1", "2"]);
    assert!(engine.execute("SELECT * FROM v").is_err());
    assert!(
        store
            .catalog_for(engine.session_id)
            .vector_indexes
            .is_empty()
    );

    // The savepoint stays, and those after it go.
    run(&["DELETE FROM t", "ROLLBACK TO b", "ROLLBACK TO a"]);
    assert_eq!(rows(), ["1"]);
    let gone = engine.execute("ROLLBACK TO b").unwrap_err().to_string();
    assert!(gone.contains("no such savepoint: b"), "{gone}");

    run(&["INSERT INTO t VALUES (3, NULL)", "COMMIT"]);
    drop(engine);
    drop(store);

    let store = DocumentStore::open(&path).unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    assert_eq!(column(&engine, "SELECT n FROM t ORDER BY n"), ["1", "3"]);
}

#[test]
fn releasing_a_savepoint_keeps_the_changes_and_shows_a_hidden_one_again() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let run = |statements: &[&str]| {
        for sql in statements {
            engine.execute(sql).unwrap();
        }
    };
    let rows = || column(&engine, "SELECT n FROM t ORDER BY n");
    run(&["CREATE TABLE t (n INT)", "BEGIN", "SAVEPOINT s"]);
    run(&["INSERT INTO t VALUES (1)", "SAVEPOINT s"]);
    run(&["INSERT INTO t VALUES (2)", "RELEASE SAVEPOINT s"]);
    assert_eq!(rows(), ["1", "2"]);
    run(&["ROLLBACK TO s"]);
    assert_eq!(rows(), [""; 0]);
    run(&["RELEASE s"]);
    assert!(engine.execute("RELEASE s").is_err());
    run(&["COMMIT"]);
}

#[rstest::rstest]
#[case("SAVEPOINT s")]
#[case("ROLLBACK TO s")]
#[case("RELEASE s")]
fn savepoints_need_the_sessions_own_transaction(#[case] sql: &str) {
    let store = DocumentStore::new();
    let owner = SqlEngine::new(&store).unwrap();
    let other = SqlEngine::new(&store).unwrap();
    assert!(owner.execute(sql).is_err());

    owner.execute("BEGIN").unwrap();
    owner.execute("SAVEPOINT s").unwrap();
    assert!(other.execute(sql).is_err());
    owner.execute(sql).unwrap();
}

#[test]
fn rolling_back_to_a_savepoint_puts_documents_back() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.md");
    std::fs::write(&file, "# A\n\none\n").unwrap();
    let mut store = DocumentStore::new();
    store
        .reindex_paths(std::slice::from_ref(&file), false)
        .unwrap();
    let mut run = |sql: &str| store.execute_sql_mut(sql).unwrap();
    let set = |s: &str| format!("UPDATE blocks SET content = '{s}' WHERE block_type = 'paragraph'");
    let read = "SELECT content FROM blocks WHERE block_type = 'paragraph'";

    run("BEGIN");
    run(&set("two"));
    run("SAVEPOINT s");
    run(&set("three"));
    run("ROLLBACK TO s");
    assert_eq!(run(read).text_rows()[0][0], "two");
    run("ROLLBACK");
    assert_eq!(run(read).text_rows()[0][0], "one");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "# A\n\none\n");
}

#[rstest::rstest]
#[case("ROLLBACK", &[])]
#[case("ROLLBACK TO s", &["1"])]
fn a_rollback_waits_for_a_write_of_the_same_session(#[case] sql: &str, #[case] left: &[&str]) {
    use std::sync::mpsc::{RecvTimeoutError, channel};
    use std::time::Duration;

    let store = DocumentStore::new();
    let session = DocumentStore::new_session_id();
    let writer = SqlEngine::with_session(&store, session).unwrap();
    for setup in [
        "CREATE TABLE t (n INT)",
        "BEGIN",
        "INSERT INTO t VALUES (1)",
        "SAVEPOINT s",
        "INSERT INTO t VALUES (2)",
    ] {
        writer.execute(setup).unwrap();
    }

    std::thread::scope(|scope| {
        let (guard, next) = writer.start_change().unwrap();
        let (done, finished) = channel();
        let store = &store;
        scope.spawn(move || {
            let engine = SqlEngine::with_session(store, session).unwrap();
            done.send(engine.execute(sql).map(|_| ()).map_err(|e| e.to_string()))
                .unwrap();
        });
        let early = finished.recv_timeout(Duration::from_millis(200));
        let stored = writer.store_change(next);
        drop(guard);

        assert_eq!(early, Err(RecvTimeoutError::Timeout));
        stored.unwrap();
        assert_eq!(finished.recv_timeout(Duration::from_secs(10)), Ok(Ok(())));
    });

    let reader = SqlEngine::with_session(&store, session).unwrap();
    assert_eq!(column(&reader, "SELECT n FROM t"), left);
}

#[rstest::rstest]
#[case::reordered("UPDATE t SET b = 5", "SELECT b, a FROM t", Some("1,5"))]
#[case::removed("UPDATE t SET b = 5", "SELECT a FROM t", None)]
#[case::removed_delete("DELETE FROM t WHERE b = 2", "SELECT a FROM t", None)]
fn a_change_uses_the_columns_of_the_table_it_rewrites(
    #[case] sql: &str,
    #[case] replacement: &str,
    #[case] expected: Option<&str>,
) {
    let store = DocumentStore::new();
    let other = SqlEngine::new(&store).unwrap();
    other
        .execute("CREATE TABLE t AS SELECT 1 AS a, 2 AS b")
        .unwrap();
    other
        .execute(&format!("CREATE TABLE replacement AS {replacement}"))
        .unwrap();

    let result = std::thread::scope(|scope| {
        let (guard, mut next) = other.start_change().unwrap();
        let store = &store;
        let change = scope.spawn(move || {
            let engine = SqlEngine::new(store).unwrap();
            engine.execute(sql).map(|_| ()).map_err(|e| e.to_string())
        });
        // Long enough for the change to start and wait for the lock.
        std::thread::sleep(std::time::Duration::from_millis(200));
        let table = std::sync::Arc::clone(next.table("replacement").unwrap());
        next.tables.insert("t".into(), table);
        other.store_change(next).unwrap();
        drop(guard);
        change.join().expect("the change panicked")
    });

    let reader = SqlEngine::new(&store).unwrap();
    match expected {
        Some(row) => {
            result.unwrap();
            assert_eq!(column(&reader, "SELECT a || ',' || b FROM t"), [row]);
        }
        None => {
            assert!(result.unwrap_err().contains("b"));
            assert_eq!(column(&reader, "SELECT a FROM t"), ["1"]);
        }
    }
}

fn store_with_registered_table() -> DocumentStore {
    let mut store = DocumentStore::new();
    store
        .register_table("t", vec!["e".into()], vec![vec!["[1,0]".into()]])
        .unwrap();
    store
        .execute_sql_mut("CREATE INDEX i ON t USING hnsw (e)")
        .unwrap();
    store
}

#[rstest::rstest]
#[case(&["BEGIN"], &["ROLLBACK"], true)]
#[case(&["BEGIN", "SAVEPOINT s"], &["ROLLBACK TO s", "COMMIT"], true)]
#[case(&["BEGIN"], &["COMMIT"], false)]
fn table_registrations_belong_to_the_open_transaction(
    #[case] before: &[&str],
    #[case] after: &[&str],
    #[case] undone: bool,
) {
    let mut store = store_with_registered_table();
    for sql in before {
        store.execute_sql_mut(sql).unwrap();
    }
    store.unregister_table("t").unwrap();
    store
        .register_table("new", vec!["x".into()], vec![])
        .unwrap();

    // Its own session sees them, others do not yet.
    assert!(store.execute_sql_mut("SELECT * FROM t").is_err());
    store.execute_sql_mut("SELECT * FROM new").unwrap();
    let other = SqlEngine::new(&store).unwrap();
    other.execute("SELECT * FROM t").unwrap();
    assert!(other.execute("SELECT * FROM new").is_err());
    drop(other);

    for sql in after {
        store.execute_sql_mut(sql).unwrap();
    }
    let catalog = store.committed();
    assert_eq!(catalog.tables.contains_key("t"), undone);
    assert_eq!(catalog.vector_indexes.contains_key("i"), undone);
    assert_eq!(catalog.tables.contains_key("new"), !undone);
}

#[rstest::rstest]
fn a_read_only_transaction_reads_one_version_while_others_write(
    #[values(
        "BEGIN READ ONLY",
        "START TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY"
    )]
    begin: &str,
    #[values("COMMIT", "ROLLBACK")] end: &str,
) {
    let (_dir, path) = empty_store_file();
    let store = DocumentStore::open(&path).unwrap();
    let reader = SqlEngine::new(&store).unwrap();
    let second = SqlEngine::new(&store).unwrap();
    let writer = SqlEngine::new(&store).unwrap();
    let count = "SELECT count(*) FROM t";
    writer.execute("CREATE TABLE t (x INT)").unwrap();
    writer.execute("INSERT INTO t VALUES (1)").unwrap();

    reader.execute(begin).unwrap();
    writer.execute("BEGIN").unwrap();
    writer.execute("INSERT INTO t VALUES (2)").unwrap();
    second.execute(begin).unwrap();
    writer.execute("COMMIT").unwrap();
    writer.execute("DROP TABLE t").unwrap();
    writer.execute("CREATE TABLE t (x INT)").unwrap();

    for engine in [&reader, &second] {
        assert_eq!(column(engine, count), ["1"]);
        engine.execute(end).unwrap();
        assert_eq!(column(engine, count), ["0"]);
        assert!(engine.execute(end).is_err());
    }
}

#[rstest::rstest]
#[case("INSERT INTO t VALUES (2)", "read-only")]
#[case("UPDATE t SET x = 2", "read-only")]
#[case("DROP TABLE t", "read-only")]
#[case("CREATE VIEW v AS SELECT 1", "read-only")]
#[case("SAVEPOINT s", "read-only")]
#[case("ROLLBACK TO s", "read-only")]
#[case("BEGIN", "already in progress")]
#[case("BEGIN READ ONLY", "already in progress")]
fn a_read_only_transaction_refuses_changes(#[case] sql: &str, #[case] reason: &str) {
    let mut store = DocumentStore::new();
    store.execute_sql_mut("CREATE TABLE t (x INT)").unwrap();
    store.execute_sql_mut("INSERT INTO t VALUES (1)").unwrap();
    store.execute_sql_mut("BEGIN READ ONLY").unwrap();
    let error = store.execute_sql_mut(sql).unwrap_err().to_string();
    assert!(error.contains(reason), "{error}");
    assert!(store.add_str("# A").is_err());

    store.execute_sql_mut("ROLLBACK").unwrap();
    assert!(store.add_str("# A").is_ok());
    let engine = SqlEngine::new(&store).unwrap();
    assert_eq!(column(&engine, "SELECT x FROM t"), ["1"]);
}

#[test]
fn a_file_is_not_vacuumed_under_a_read_only_transaction() {
    let (_dir, path) = empty_store_file();
    let mut store = DocumentStore::open(&path).unwrap();
    let session = DocumentStore::new_session_id();
    let run = |store: &DocumentStore, sql: &str| {
        SqlEngine::with_session(store, session)
            .unwrap()
            .execute(sql)
            .unwrap();
    };
    run(&store, "BEGIN READ ONLY");
    assert!(store.vacuum(&path).is_err());
    run(&store, "COMMIT");
    store.vacuum(&path).unwrap();

    // One whose engine is gone holds nothing up.
    SqlEngine::new(&store)
        .unwrap()
        .execute("BEGIN READ ONLY")
        .unwrap();
    store.vacuum(&path).unwrap();
}

#[test]
fn modes_that_contradict_are_refused() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    assert!(engine.execute("BEGIN READ ONLY, READ WRITE").is_err());
    engine
        .execute("BEGIN ISOLATION LEVEL SERIALIZABLE, READ WRITE")
        .unwrap();
    engine.execute("CREATE TABLE t (x INT)").unwrap();
    engine.execute("COMMIT").unwrap();
}

#[test]
fn reads_together_hold_up_no_changes() {
    let store = DocumentStore::new();
    let writer = SqlEngine::new(&store).unwrap();
    let reader = SqlEngine::new(&store).unwrap();
    writer.execute("CREATE TABLE t (x INT)").unwrap();
    writer.execute("BEGIN").unwrap();
    writer.execute("INSERT INTO t VALUES (1)").unwrap();

    let read = ParsedStatement::parse("SELECT count(*) FROM t").unwrap();
    let out = reader.execute_transaction(&[read.clone(), read]).unwrap();
    assert_eq!(out.len(), 2);
    assert!(out.iter().all(|o| o.text_rows() == [["0"]]));
    writer.execute("COMMIT").unwrap();
    assert_eq!(column(&reader, "SELECT count(*) FROM t"), ["1"]);
}

#[rstest::rstest]
fn a_change_waits_for_the_transaction_to_end(
    #[values("INSERT INTO t VALUES (2)", "BEGIN")] sql: &str,
    #[values(true, false)] abandoned: bool,
) {
    let mut store = DocumentStore::new();
    store.set_busy_timeout(Duration::from_secs(30));
    let store = &store;
    let started = Instant::now();
    SqlEngine::new(store)
        .unwrap()
        .execute("CREATE TABLE t (x INT)")
        .unwrap();
    let (opened, is_open) = std::sync::mpsc::channel();

    std::thread::scope(|s| {
        s.spawn(move || {
            let owner = SqlEngine::new(store).unwrap();
            owner.execute("BEGIN").unwrap();
            owner.execute("INSERT INTO t VALUES (1)").unwrap();
            opened.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(100));

            if !abandoned {
                owner.execute("COMMIT").unwrap();
            }
        });
        is_open.recv().unwrap();
        SqlEngine::new(store).unwrap().execute(sql).unwrap();
    });
    assert!(started.elapsed() < Duration::from_secs(20));

    let rows = column(&SqlEngine::new(store).unwrap(), "SELECT x FROM t");
    assert_eq!(rows.contains(&"1".to_string()), !abandoned);
}

#[test]
fn waiting_ends_at_the_timeout_or_the_statements_deadline() {
    let mut store = DocumentStore::new();
    store.set_busy_timeout(Duration::from_millis(60));
    let session = DocumentStore::new_session_id();
    let begin = |store: &DocumentStore| {
        SqlEngine::with_session(store, session)
            .unwrap()
            .execute("BEGIN")
            .unwrap();
    };
    begin(&store);
    let started = Instant::now();
    let refused = SqlEngine::new(&store)
        .unwrap()
        .execute("CREATE TABLE t (x INT)");
    assert!(matches!(refused, Err(MqdbError::Busy)));
    assert!(started.elapsed() >= Duration::from_millis(60));

    store.set_busy_timeout(Duration::from_secs(60));
    let limits = QueryLimits {
        deadline: Some(Instant::now() + Duration::from_millis(60)),
        max_intermediate_rows: None,
    };
    let limited = SqlEngine::new(&store).unwrap().with_limits(limits);
    let error = limited.execute("CREATE TABLE t (x INT)").unwrap_err();
    assert!(error.is_timeout(), "{error}");
}

#[test]
fn waiting_ends_at_the_timeout_during_a_long_statement_of_the_transaction() {
    let mut store = DocumentStore::new();
    store.set_busy_timeout(Duration::from_millis(60));
    let store = &store;
    let session = DocumentStore::new_session_id();
    let owner = SqlEngine::with_session(store, session).unwrap();
    owner.execute("CREATE TABLE t (x INT)").unwrap();
    owner.execute("BEGIN").unwrap();
    // As a statement holds it while it runs.
    let guard = store.lock_catalog(session).unwrap();
    let (done, ended) = std::sync::mpsc::channel();

    std::thread::scope(|s| {
        s.spawn(move || {
            let engine = SqlEngine::new(store).unwrap();
            let started = Instant::now();
            let refused = engine.execute("INSERT INTO t VALUES (1)");
            done.send((refused, started.elapsed())).unwrap();
        });
        let waited = ended.recv_timeout(Duration::from_secs(20));
        drop(guard);
        let (refused, elapsed) = waited.expect("still waiting for the lock");
        assert!(matches!(refused, Err(MqdbError::Busy)));
        assert!(elapsed >= Duration::from_millis(60));
    });
}

#[test]
fn a_change_outside_a_transaction_is_waited_for_without_a_timeout() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE TABLE t (x INT)").unwrap();
    let guard = store.lock_catalog(DocumentStore::new_session_id()).unwrap();

    std::thread::scope(|s| {
        let waiting = s.spawn(|| {
            SqlEngine::new(&store)
                .unwrap()
                .execute("INSERT INTO t VALUES (1)")
                .map(|_| ())
        });
        std::thread::sleep(Duration::from_millis(100));
        assert!(!waiting.is_finished());
        drop(guard);
        waiting.join().unwrap().unwrap();
    });
}

#[test]
fn a_read_only_transaction_keeps_the_attached_databases() {
    let (_dir, path) = empty_store_file();
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let attach = |alias: &str| format!("ATTACH DATABASE '{}' AS {alias}", path.display());
    engine.execute(&attach("other")).unwrap();
    engine.execute("BEGIN READ ONLY").unwrap();

    for sql in [attach("more").as_str(), "DETACH other"] {
        let error = engine.execute(sql).unwrap_err().to_string();
        assert!(error.contains("read-only transaction"), "{error}");
    }

    engine.execute("SELECT * FROM other.blocks").unwrap();
    engine.execute("ROLLBACK").unwrap();
    engine.execute("SELECT * FROM other.blocks").unwrap();
    assert!(engine.execute("SELECT * FROM more.blocks").is_err());

    // One that writes still allows both.
    engine.execute("BEGIN").unwrap();
    engine.execute("DETACH other").unwrap();
    engine.execute(&attach("more")).unwrap();
    engine.execute("COMMIT").unwrap();
}

#[test]
fn a_transaction_writes_each_changed_row_segment_once() {
    let (_dir, path) = empty_store_file();
    let store = DocumentStore::open(&path).unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let run = |sql: &str| engine.execute(sql).unwrap().text_rows();
    let size = || std::fs::metadata(&path).unwrap().len();

    run("CREATE TABLE t (id INTEGER, n INTEGER)");
    let values: Vec<_> = (0..2000).map(|i| format!("({i}, 0)")).collect();
    run(&format!("INSERT INTO t VALUES {}", values.join(",")));
    let before = size();

    run("BEGIN");
    for i in 0..50 {
        run(&format!("UPDATE t SET n = n + 1 WHERE id = {}", i % 3));
    }
    assert_eq!(size(), before);
    run("COMMIT");

    // One row segment, the directory and the catalog.
    assert_eq!(size() - before, 3 * 8192);
}

#[test]
fn rows_changed_in_a_transaction_are_there_after_reopening() {
    let (_dir, path) = empty_store_file();
    let expected = {
        let store = DocumentStore::open(&path).unwrap();
        let engine = SqlEngine::new(&store).unwrap();
        let run = |sql: &str| engine.execute(sql).unwrap().text_rows();

        run("CREATE TABLE t (id INTEGER, n INTEGER)");
        let values: Vec<_> = (0..700).map(|i| format!("({i}, 0)")).collect();
        run(&format!("INSERT INTO t VALUES {}", values.join(",")));

        run("BEGIN");
        run("INSERT INTO t VALUES (1000, 1), (1001, 1)");
        run("UPDATE t SET n = 2 WHERE id IN (5, 1000)");
        run("SAVEPOINT s");
        run("DELETE FROM t WHERE id < 300");
        run("ROLLBACK TO s");
        run("DELETE FROM t WHERE id IN (6, 699, 1001)");
        run("INSERT INTO t VALUES (1002, 3)");
        run("UPDATE t SET n = 4 WHERE id = 1002");
        run("COMMIT");
        run("SELECT * FROM t")
    };

    let store = DocumentStore::open(&path).unwrap();
    let rows = SqlEngine::new(&store)
        .unwrap()
        .execute("SELECT * FROM t")
        .unwrap()
        .text_rows();

    assert_eq!(rows.len(), 700);
    assert_eq!(rows, expected);
}
