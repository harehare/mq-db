use crate::{DocumentStore, SqlEngine};

fn setup(engine: &SqlEngine<'_>) {
    for sql in [
        "CREATE TABLE t (a INT NOT NULL, b TEXT, c INT UNIQUE, d TEXT DEFAULT 'x')",
        "CREATE INDEX t_d ON t (d)",
        "INSERT INTO t (a, b, c) VALUES (1, 'one', 10), (2, 'two', 20)",
    ] {
        engine.execute(sql).unwrap();
    }
}

fn rows(engine: &SqlEngine<'_>, sql: &str) -> Vec<Vec<String>> {
    engine.execute(sql).unwrap().text_rows()
}

#[test]
fn dropping_a_column_keeps_what_the_others_declare() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.mq-db");
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    setup(&engine);

    engine.execute("ALTER TABLE t DROP COLUMN b").unwrap();
    engine
        .execute("INSERT INTO t (a, c) VALUES (3, 30)")
        .unwrap();
    store.save(&path).unwrap();
    let reopened = DocumentStore::open(&path).unwrap();
    let engine = SqlEngine::new(&reopened).unwrap();

    let out = engine.execute("SELECT * FROM t ORDER BY a").unwrap();
    assert_eq!(out.columns, ["a", "c", "d"]);
    assert_eq!(
        out.text_rows(),
        [["1", "10", "x"], ["2", "20", "x"], ["3", "30", "x"]]
    );
    assert!(
        engine
            .execute("INSERT INTO t (a, c) VALUES (4, 30)")
            .is_err()
    );
    assert!(engine.execute("INSERT INTO t (c) VALUES (40)").is_err());
    assert_eq!(
        rows(&engine, "SELECT a FROM t WHERE d = 'x' AND c = 20"),
        [["2"]]
    );
}

#[test]
fn a_renamed_column_is_read_by_its_new_name() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    setup(&engine);

    engine
        .execute("ALTER TABLE t RENAME COLUMN c TO n")
        .unwrap();

    assert_eq!(rows(&engine, "SELECT n FROM t WHERE n = 20"), [["20"]]);
    assert!(engine.execute("SELECT c FROM t").is_err());
}

#[rstest::rstest]
#[case::unique("ALTER TABLE t DROP COLUMN c", "key or an index")]
#[case::indexed("ALTER TABLE t DROP COLUMN d", "key or an index")]
#[case::unknown("ALTER TABLE t DROP COLUMN z", "no column")]
#[case::taken("ALTER TABLE t RENAME COLUMN a TO b", "already exists")]
#[case::viewed_drop("ALTER TABLE t DROP COLUMN b", "view 'v'")]
#[case::viewed_rename("ALTER TABLE t RENAME COLUMN b TO z", "view 'v'")]
fn a_change_that_would_break_something_is_refused(#[case] sql: &str, #[case] why: &str) {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    setup(&engine);
    engine.execute("CREATE VIEW v AS SELECT b FROM t").unwrap();

    let error = engine.execute(sql).unwrap_err().to_string();

    assert!(error.contains(why), "{error}");
    assert_eq!(rows(&engine, "SELECT * FROM t").len(), 2);
    assert_eq!(rows(&engine, "SELECT * FROM v").len(), 2);
}

#[test]
fn a_missing_column_may_be_dropped_if_exists() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    setup(&engine);

    engine
        .execute("ALTER TABLE t DROP COLUMN IF EXISTS z")
        .unwrap();
}
