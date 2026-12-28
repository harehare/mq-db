use crate::{DocumentStore, SqlEngine, Value};

fn table(engine: &SqlEngine<'_>) {
    for sql in [
        "CREATE TABLE t (a INT, b TEXT)",
        "INSERT INTO t VALUES (1, 'x'), (2, 'y'), (NULL, 'n'), (NULL, 'n')",
    ] {
        engine.execute(sql).unwrap();
    }
}

fn fails(engine: &SqlEngine<'_>, sql: &str) {
    let error = engine.execute(sql).unwrap_err().to_string();

    assert!(error.contains("UNIQUE constraint failed: t."), "{error}");
}

#[test]
fn refuses_repeated_values_until_dropped() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    table(&engine);
    engine.execute("CREATE UNIQUE INDEX u ON t (a)").unwrap();

    fails(&engine, "INSERT INTO t VALUES (1, 'z')");
    fails(&engine, "UPDATE t SET a = 2 WHERE a = 1");
    engine
        .execute("INSERT INTO t VALUES (1, 'z') ON CONFLICT (a) DO UPDATE SET b = excluded.b")
        .unwrap();
    let out = engine.execute("SELECT b FROM t WHERE a = 1").unwrap();
    assert_eq!(out.rows, vec![vec![Value::str("z")]]);

    engine.execute("DROP INDEX u").unwrap();
    engine.execute("INSERT INTO t VALUES (1, 'w')").unwrap();
}

#[rstest::rstest]
#[case::repeated("CREATE UNIQUE INDEX u ON t (b)")]
#[case::repeated_pair("CREATE UNIQUE INDEX u ON t (b, b)")]
fn is_not_created_over_repeated_values(#[case] sql: &str) {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    table(&engine);
    engine.execute("INSERT INTO t VALUES (3, 'x')").unwrap();

    assert!(engine.execute(sql).is_err());

    engine.execute("INSERT INTO t VALUES (4, 'x')").unwrap();
    let out = engine.execute("SHOW INDEXES").unwrap();
    assert!(out.rows.is_empty(), "{:?}", out.rows);
}

#[test]
fn dropping_it_keeps_the_constraint_of_the_table() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE TABLE t (a INT UNIQUE)").unwrap();
    engine.execute("INSERT INTO t VALUES (1)").unwrap();
    engine.execute("CREATE UNIQUE INDEX u ON t (a)").unwrap();
    engine.execute("DROP INDEX u").unwrap();

    fails(&engine, "INSERT INTO t VALUES (1)");
}

#[test]
fn survives_reopening() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.mq-db");
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    table(&engine);
    engine.execute("CREATE UNIQUE INDEX u ON t (a)").unwrap();
    store.save(&path).unwrap();

    let store = DocumentStore::open(&path).unwrap();
    let engine = SqlEngine::new(&store).unwrap();

    fails(&engine, "INSERT INTO t VALUES (1, 'z')");
    engine.execute("DROP INDEX u").unwrap();
    engine.execute("INSERT INTO t VALUES (1, 'z')").unwrap();
}
