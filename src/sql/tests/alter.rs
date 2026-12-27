use super::*;

fn rows(store: &DocumentStore, sql: &str) -> Vec<Vec<String>> {
    SqlEngine::new(store)
        .unwrap()
        .execute(sql)
        .unwrap()
        .text_rows()
}

fn error(store: &DocumentStore, sql: &str) -> String {
    let engine = SqlEngine::new(store).unwrap();
    engine.execute(sql).unwrap_err().to_string()
}

#[test]
fn a_column_left_out_gets_its_default() {
    let (_dir, path) = super::transaction::empty_store_file();
    let store = DocumentStore::open(&path).unwrap();
    rows(
        &store,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER DEFAULT -007, s TEXT DEFAULT 'it''s', \
         r REAL DEFAULT 1.50, b TEXT)",
    );
    let check = |store: &DocumentStore, id: u32| {
        rows(store, &format!("INSERT INTO t (id) VALUES ({id})"));
        rows(
            store,
            &format!(
                "INSERT INTO t VALUES ({}, DEFAULT, NULL, DEFAULT, DEFAULT)",
                id + 1
            ),
        );
        rows(
            store,
            &format!("INSERT INTO t (s, id) VALUES (DEFAULT, {})", id + 2),
        );
        rows(
            store,
            &format!("INSERT INTO t (id, n) SELECT {}, NULL", id + 3),
        );
        assert_eq!(
            rows(
                store,
                &format!("SELECT n, s, r, b FROM t WHERE id >= {id} ORDER BY id")
            ),
            [
                ["-7", "it's", "1.5", "NULL"],
                ["-7", "NULL", "1.5", "NULL"],
                ["-7", "it's", "1.5", "NULL"],
                ["NULL", "it's", "1.5", "NULL"],
            ]
        );
    };
    check(&store, 1);
    rows(
        &store,
        "INSERT INTO t (id) VALUES (1) ON CONFLICT (id) DO UPDATE SET b = excluded.s",
    );
    assert_eq!(rows(&store, "SELECT b FROM t WHERE id = 1"), [["it's"]]);
    drop(store);

    let mut store = DocumentStore::open(&path).unwrap();
    check(&store, 10);
    store.vacuum(&path).unwrap();
    drop(store);
    check(&DocumentStore::open(&path).unwrap(), 20);
}

#[test]
fn a_default_can_be_the_time_of_the_insert() {
    let store = DocumentStore::new();
    rows(
        &store,
        "CREATE TABLE t (a INT, at TEXT DEFAULT CURRENT_TIMESTAMP, d TEXT DEFAULT CURRENT_DATE)",
    );
    let before = rows(&store, "SELECT CURRENT_TIMESTAMP");
    rows(&store, "INSERT INTO t (a) VALUES (1), (2)");
    let after = rows(&store, "SELECT CURRENT_TIMESTAMP");
    let found = rows(&store, "SELECT at, d FROM t");
    assert_eq!(found[0], found[1]);
    assert!(
        before[0][0] <= found[0][0] && found[0][0] <= after[0][0],
        "{found:?}"
    );
    assert!(found[0][0].starts_with(&found[0][1]), "{found:?}");
}

#[rstest::rstest]
fn a_default_must_be_a_constant(
    #[values("a", "random()", "(SELECT 1)", "1 + 1", "$1", "1 DEFAULT 2")] default: &str,
    #[values(
        "CREATE TABLE u (a INT, b INT DEFAULT {})",
        "ALTER TABLE t ADD COLUMN b INT DEFAULT {}"
    )]
    sql: &str,
) {
    let store = DocumentStore::new();
    rows(&store, "CREATE TABLE t (a INT)");
    let error = error(&store, &sql.replace("{}", default));
    assert!(error.contains("DEFAULT"), "{error}");
}

#[test]
fn desc_shows_defaults() {
    let store = DocumentStore::new();
    rows(&store, "CREATE TABLE t (a INT)");
    assert_eq!(rows(&store, "DESC t"), [["a", "integer"]]);
    rows(&store, "ALTER TABLE t ADD COLUMN b TEXT DEFAULT 'x'");
    assert_eq!(
        rows(&store, "DESC t"),
        [["a", "integer", "NULL"], ["b", "text", "'x'"]]
    );
}

#[test]
fn an_added_column_has_its_default_in_earlier_rows() {
    let (_dir, path) = super::transaction::empty_store_file();
    let store = DocumentStore::open(&path).unwrap();
    for sql in [
        "CREATE TABLE t (id TEXT PRIMARY KEY, v TEXT)",
        "INSERT INTO t SELECT value, '[1,' || value || ']' FROM generate_series(1, 3000)",
        "CREATE INDEX i ON t USING hnsw (v)",
        "CREATE VIEW w AS SELECT * FROM t WHERE id = '7'",
        "ALTER TABLE t ADD COLUMN n INTEGER NOT NULL DEFAULT 5, ADD COLUMN note TEXT",
        "ALTER TABLE t ADD COLUMN IF NOT EXISTS N TEXT",
        "ALTER TABLE IF EXISTS missing ADD COLUMN a TEXT",
        "INSERT INTO t (id) VALUES ('new')",
        "UPDATE t SET n = n + 1 WHERE id = '2999'",
    ] {
        rows(&store, sql);
    }
    let reopened = DocumentStore::load(&path).unwrap();

    for store in [&store, &reopened] {
        assert_eq!(
            rows(store, "SELECT * FROM w"),
            [["7", "[1,7]", "5", "NULL"]]
        );
        assert_eq!(
            rows(store, "SELECT count(*), sum(n) FROM t"),
            [["3001", "15006"]]
        );
        assert_eq!(rows(store, "SELECT n FROM t WHERE id = 'new'"), [["5"]]);
        assert_eq!(rows(store, "SHOW INDEXES").len(), 1);
    }

    assert!(error(&store, "INSERT INTO t (id) VALUES ('7')").contains("UNIQUE"));
    assert!(error(&store, "INSERT INTO t (id, n) VALUES ('8000', NULL)").contains("NOT NULL"));
}

#[rstest::rstest]
#[case("ALTER TABLE t ADD COLUMN A TEXT", "already exists")]
#[case("ALTER TABLE t ADD COLUMN b TEXT, ADD COLUMN b TEXT", "already exists")]
#[case("ALTER TABLE t ADD COLUMN b TEXT NOT NULL", "needs a DEFAULT")]
#[case(
    "ALTER TABLE t ADD COLUMN b TEXT NOT NULL DEFAULT NULL",
    "needs a DEFAULT"
)]
#[case("ALTER TABLE missing ADD COLUMN b TEXT", "unknown table")]
#[case("ALTER TABLE blocks ADD COLUMN b TEXT", "built-in")]
fn a_refused_alter_changes_nothing(#[case] sql: &str, #[case] reason: &str) {
    let store = DocumentStore::new();
    rows(&store, "CREATE TABLE t (a INT)");
    rows(&store, "INSERT INTO t VALUES (1)");
    let error = error(&store, sql);
    assert!(error.contains(reason), "{error}");
    assert_eq!(rows(&store, "SELECT * FROM t"), [["1"]]);
}

#[test]
fn an_added_column_rolls_back() {
    let (_dir, path) = super::transaction::empty_store_file();
    let store = DocumentStore::open(&path).unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    for sql in [
        "CREATE TABLE t (a INT)",
        "INSERT INTO t VALUES (1)",
        "BEGIN",
        "ALTER TABLE t ADD COLUMN b INT DEFAULT 2",
        "ROLLBACK",
        "INSERT INTO t VALUES (3)",
    ] {
        engine.execute(sql).unwrap();
    }

    for store in [&store, &DocumentStore::load(&path).unwrap()] {
        assert_eq!(rows(store, "SELECT * FROM t ORDER BY a"), [["1"], ["3"]]);
    }
}

#[rstest::rstest]
#[case::star("(x)", "SELECT * FROM t", &["1"])]
#[case::qualified("(x, y)", "SELECT T.*, 7 FROM t", &["1", "7"])]
#[case::alias("(x, y, z)", "SELECT * FROM t AS k JOIN u ON k.a = u.a", &["1", "1", "5"])]
#[case::nested("(x)", "SELECT * FROM (SELECT * FROM t) s", &["1"])]
#[case::union("(x)", "SELECT * FROM t UNION SELECT a FROM u", &["1"])]
#[case::own_exclude("(x)", "SELECT * EXCLUDE (a) FROM u, t WHERE t.a = 1", &["5"])]
#[case::no_star("(x)", "SELECT a FROM t", &["1"])]
fn a_view_with_column_names_survives_an_added_column(
    #[case] names: &str,
    #[case] query: &str,
    #[case] expected: &[&str],
) {
    let (_dir, path) = super::transaction::empty_store_file();
    let store = DocumentStore::open(&path).unwrap();
    // `u` has a column of the same name as the one added.
    rows(&store, "CREATE TABLE t (a INT)");
    rows(&store, "CREATE TABLE u (a INT, b INT)");
    rows(&store, "INSERT INTO t VALUES (1)");
    rows(&store, "INSERT INTO u VALUES (1, 5)");
    rows(&store, &format!("CREATE VIEW v {names} AS {query}"));
    drop(store);

    // The view was stored before.
    let store = DocumentStore::open(&path).unwrap();
    assert_eq!(rows(&store, "SELECT * FROM v"), [expected]);
    rows(&store, "ALTER TABLE t ADD COLUMN b INT DEFAULT 9");
    rows(&store, "ALTER TABLE t ADD COLUMN \"c d\" INT DEFAULT 9");

    for store in [&store, &DocumentStore::load(&path).unwrap()] {
        assert_eq!(rows(store, "SELECT * FROM v"), [expected]);
        assert_eq!(rows(store, "SELECT * FROM t"), [["1", "9", "9"]]);
    }
}

#[test]
fn a_column_that_would_break_a_view_is_refused() {
    let store = DocumentStore::new();
    for sql in [
        "CREATE TABLE t (a INT)",
        "INSERT INTO t VALUES (1)",
        "CREATE VIEW w AS SELECT * FROM t",
        "CREATE VIEW v (x) AS SELECT * FROM w",
    ] {
        rows(&store, sql);
    }
    let error = error(&store, "ALTER TABLE t ADD COLUMN b INT");
    assert!(error.contains("view 'v'"), "{error}");
    assert_eq!(rows(&store, "SELECT x FROM v"), [["1"]]);
    assert_eq!(rows(&store, "DESC t").len(), 1);

    rows(&store, "DROP VIEW v");
    rows(&store, "ALTER TABLE t ADD COLUMN b INT");
}

#[test]
fn a_view_broken_before_does_not_prevent_an_added_column() {
    let store = DocumentStore::new();
    for sql in [
        "CREATE TABLE t (a INT)",
        "CREATE TABLE gone (a INT)",
        "CREATE VIEW v (x) AS SELECT t.a FROM t, gone",
        "DROP TABLE gone",
        "ALTER TABLE t ADD COLUMN b INT",
    ] {
        rows(&store, sql);
    }
    assert_eq!(rows(&store, "DESC t").len(), 2);
}
