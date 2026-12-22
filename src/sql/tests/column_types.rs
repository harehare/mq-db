use super::*;

fn run(sql: &str) -> Vec<String> {
    let store = DocumentStore::new();

    SqlEngine::new(&store)
        .unwrap()
        .execute(sql)
        .unwrap()
        .text_rows()
        .into_iter()
        .map(|row| row.join(","))
        .collect()
}

#[rstest::rstest]
#[case("SELECT 5.0 = 5, 5 = 5.0, 5.5 = 5", "true,true,false")]
#[case(
    "SELECT 1.5 = '1.5', 1.5 > '1', 2 > '1.5', '1.5' < 2",
    "true,true,true,true"
)]
#[case("SELECT 5 IN (5.0), 5.0 IN ('5')", "true,true")]
#[case(
    "SELECT count(*) FROM (VALUES (5), (6)) a(x) JOIN (VALUES (5.0), (6.5)) b(y) ON a.x = b.y",
    "1"
)]
#[case(
    "SELECT count(*) FROM (VALUES (1.5)) a(x) JOIN (VALUES ('1.5')) b(y) ON a.x = b.y",
    "1"
)]
fn numbers_compare_by_value_across_types(#[case] sql: &str, #[case] expected: &str) {
    assert_eq!(run(sql), [expected], "{sql}");
}

fn store(setup: &[&str]) -> DocumentStore {
    let mut store = DocumentStore::new();

    for sql in setup {
        store.execute_sql_mut(sql).unwrap();
    }

    store
}

fn rows(store: &mut DocumentStore, sql: &str) -> Vec<String> {
    store
        .execute_sql_mut(sql)
        .unwrap()
        .text_rows()
        .into_iter()
        .map(|row| row.join(","))
        .collect()
}

const SETUP: [&str; 2] = [
    "CREATE TABLE t (name TEXT, n INTEGER, m BIGINT, price DECIMAL(10, 2))",
    "INSERT INTO t VALUES ('a', 5, 10, 1.50), ('010', '010', 9, '10'), ('c', NULL, 1, 2.25)",
];

#[rstest::rstest]
#[case("SELECT name FROM t WHERE n > m", &["010"])]
#[case("SELECT name FROM t WHERE price > n", &[])]
#[case("SELECT name FROM t ORDER BY price", &["a", "c", "010"])]
#[case("SELECT max(n), max(price), sum(n) FROM t", &["10,10,15"])]
#[case("SELECT name FROM t WHERE price = 1.5", &["a"])]
#[case("SELECT name FROM t WHERE price = '1.5'", &["a"])]
#[case("SELECT name FROM t WHERE n = '10'", &["010"])]
#[case("SELECT name FROM t WHERE name = '010'", &["010"])]
#[case("SELECT n, price FROM t WHERE name = '010'", &["10,10"])]
#[case("SELECT name FROM t WHERE n > 7.5", &["010"])]
#[case(
    "SELECT name FROM t JOIN (VALUES ('5')) v(x) ON t.n = v.x",
    &["a"]
)]
#[case("SELECT name FROM t WHERE n LIKE '1%'", &["010"])]
#[case(
    "SELECT length(n), upper(n), substring(n, 1, 1), trim(n), lpad(n, 3, '0') FROM t WHERE name = '010'",
    &["2,10,1,10,010"]
)]
#[case("DESCRIBE t", &["name,text", "n,integer", "m,integer", "price,real"])]
fn typed_columns(#[case] sql: &str, #[case] expected: &[&str]) {
    assert_eq!(rows(&mut store(&SETUP), sql), expected, "{sql}");
}

#[rstest::rstest]
#[case("UPDATE t SET n = '007' WHERE name = 'a'", "7")]
#[case("UPDATE t SET n = 'n/a' WHERE name = 'a'", "n/a")]
#[case("UPDATE t SET n = 1.5 WHERE name = 'a'", "1.5")]
#[case(
    "UPDATE t SET n = '12345678901234567890' WHERE name = 'a'",
    "12345678901234567890"
)]
#[case(
    "UPDATE t SET n = '0.1234567890123456789' WHERE name = 'a'",
    "0.1234567890123456789"
)]
fn writes_keep_what_is_not_a_plain_number(#[case] update: &str, #[case] expected: &str) {
    let mut store = store(&SETUP);
    store.execute_sql_mut(update).unwrap();

    assert_eq!(
        rows(&mut store, "SELECT n FROM t WHERE name = 'a'"),
        [expected]
    );
}

#[test]
fn unique_sees_equal_numbers_and_upsert_compares_them() {
    let mut store = store(&["CREATE TABLE c (id INTEGER PRIMARY KEY, n INTEGER)"]);
    store
        .execute_sql_mut("INSERT INTO c VALUES (1, 9)")
        .unwrap();

    assert!(
        store
            .execute_sql_mut("INSERT INTO c VALUES ('01', 0)")
            .is_err()
    );

    let upsert = "INSERT INTO c VALUES (1, 10) ON CONFLICT (id) DO UPDATE \
                  SET n = excluded.n WHERE excluded.n > c.n RETURNING n + 1";

    assert_eq!(rows(&mut store, upsert), ["11"]);
}

#[test]
fn create_table_as_keeps_numeric_columns() {
    let mut store = store(&SETUP);
    store
        .execute_sql_mut("CREATE TABLE u AS SELECT name, n, price FROM t")
        .unwrap();

    assert_eq!(
        rows(&mut store, "DESCRIBE u"),
        ["name,text", "n,integer", "price,real"]
    );
}

#[test]
fn types_survive_reopening_compaction_and_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("t.mq-db");
    DocumentStore::new().save(&db).unwrap();
    let mut store = DocumentStore::open(&db).unwrap();

    for sql in SETUP {
        store.execute_sql_mut(sql).unwrap();
    }

    for sql in ["BEGIN", "DROP TABLE t", "ROLLBACK"] {
        store.execute_sql_mut(sql).unwrap();
    }

    store
        .execute_sql_mut("CREATE TABLE plain (x TEXT)")
        .unwrap();
    drop(store);
    let copy = dir.path().join("copy.mq-db");
    DocumentStore::open(&db).unwrap().save(&copy).unwrap();
    assert_eq!(
        rows(
            &mut DocumentStore::open(&copy).unwrap(),
            "SELECT name FROM t WHERE n > m"
        ),
        ["010"]
    );
    let mut store = DocumentStore::open(&db).unwrap();

    assert_eq!(rows(&mut store, "SELECT name FROM t WHERE n > m"), ["010"]);
}
