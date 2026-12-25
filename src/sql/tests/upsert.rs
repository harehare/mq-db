use super::*;
use crate::sql::ParsedStatement;

const SETUP: [&str; 2] = [
    "CREATE TABLE t (id TEXT PRIMARY KEY, name TEXT UNIQUE, n TEXT)",
    "INSERT INTO t VALUES ('1', 'a', '10'), ('2', 'b', '20')",
];

fn store() -> DocumentStore {
    let mut store = DocumentStore::new();

    for sql in SETUP {
        store.execute_sql_mut(sql).unwrap();
    }

    store
}

fn rows(store: &mut DocumentStore, sql: &str) -> Vec<String> {
    store
        .execute_sql_mut(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .text_rows()
        .iter()
        .map(|r| r.join(" "))
        .collect()
}

const ALL: &str = "SELECT * FROM t ORDER BY id";

#[rstest::rstest]
#[case(
    "INSERT OR IGNORE INTO t VALUES ('1', 'z', '0'), ('3', 'c', '30')",
    "1",
    &["1 a 10", "2 b 20", "3 c 30"]
)]
#[case(
    "INSERT INTO t VALUES ('1', 'z', '0') ON CONFLICT DO NOTHING",
    "0",
    &["1 a 10", "2 b 20"]
)]
#[case(
    "INSERT INTO t VALUES ('3', 'c', '30'), ('3', 'd', '40') ON CONFLICT (id) DO NOTHING",
    "1",
    &["1 a 10", "2 b 20", "3 c 30"]
)]
// Replaces both rows the new one clashes with.
#[case(
    "INSERT OR REPLACE INTO t VALUES ('1', 'b', '0')",
    "1",
    &["1 b 0"]
)]
#[case("REPLACE INTO t VALUES ('2', 'b', '0')", "1", &["1 a 10", "2 b 0"])]
#[case(
    "INSERT INTO t VALUES ('1', 'x', '5'), ('3', 'c', '30') \
     ON CONFLICT (id) DO UPDATE SET n = t.n + excluded.n",
    "2",
    &["1 a 15", "2 b 20", "3 c 30"]
)]
// An unqualified column is the stored one.
#[case(
    "INSERT INTO t VALUES ('2', 'x', '5') ON CONFLICT (id) DO UPDATE SET n = n + 1",
    "1",
    &["1 a 10", "2 b 21"]
)]
#[case(
    "INSERT INTO t VALUES ('1', 'x', '5'), ('2', 'y', '50') \
     ON CONFLICT (id) DO UPDATE SET n = excluded.n \
     WHERE CAST(excluded.n AS INTEGER) > CAST(t.n AS INTEGER)",
    "1",
    &["1 a 10", "2 b 50"]
)]
#[case(
    "INSERT INTO t VALUES ('3', 'c', '1'), ('3', 'c', '2') \
     ON CONFLICT (id) DO UPDATE SET n = excluded.n",
    "2",
    &["1 a 10", "2 b 20", "3 c 2"]
)]
fn conflict_clauses(#[case] sql: &str, #[case] count: &str, #[case] expected: &[&str]) {
    let mut store = store();

    assert_eq!(rows(&mut store, sql), [count], "{sql}");
    assert_eq!(rows(&mut store, ALL), expected, "{sql}");
}

#[rstest::rstest]
#[case(
    "INSERT INTO t VALUES ('3', 'c', '30') RETURNING *",
    &["3 c 30"]
)]
#[case(
    "INSERT INTO t (id, name) VALUES ('3', 'c') RETURNING upper(name) AS u, n",
    &["C NULL"]
)]
#[case(
    "INSERT INTO t VALUES ('1', 'z', '0'), ('3', 'c', '30') ON CONFLICT DO NOTHING RETURNING id",
    &["3"]
)]
#[case("UPDATE t SET n = n + 1 WHERE id = '2' RETURNING id, n", &["2 21"])]
#[case("DELETE FROM t WHERE n > 5 RETURNING name", &["a", "b"])]
#[case("DELETE FROM t WHERE id = 'no' RETURNING *", &[])]
fn returning_lists_the_affected_rows(#[case] sql: &str, #[case] expected: &[&str]) {
    assert_eq!(rows(&mut store(), sql), expected, "{sql}");
}

#[rstest::rstest]
#[case(
    "INSERT INTO t VALUES ('1', 'z', '0') ON CONFLICT (n) DO NOTHING",
    "no UNIQUE"
)]
#[case(
    "INSERT INTO t VALUES ('1', 'z', '0') ON CONFLICT DO UPDATE SET n = '1'",
    "key columns"
)]
// A clash outside the named key is still a violation.
#[case(
    "INSERT INTO t VALUES ('9', 'a', '0') ON CONFLICT (id) DO NOTHING",
    "UNIQUE constraint"
)]
#[case(
    "INSERT INTO t VALUES ('1', 'x', '0') ON CONFLICT (id) DO UPDATE SET name = 'b'",
    "UNIQUE constraint"
)]
#[case(
    "INSERT INTO t VALUES ('1', 'x', '0') ON CONFLICT (id) DO UPDATE SET nope = 1",
    "nope"
)]
#[case(
    "INSERT INTO t VALUES ('1', 'x', '0') ON CONFLICT (id) DO UPDATE SET n = nope",
    "nope"
)]
#[case("INSERT INTO t VALUES ('3', 'c', '0') RETURNING nope", "nope")]
#[case("UPDATE t SET n = '0' RETURNING nope", "nope")]
#[case("DELETE FROM t RETURNING nope", "nope")]
#[case("DELETE FROM t RETURNING count(*)", "aggregate")]
#[case("DELETE FROM t RETURNING (SELECT 1)", "subquery")]
#[case("DELETE FROM blocks RETURNING *", "blocks")]
#[case("INSERT OR IGNORE INTO blocks (content) VALUES ('x')", "blocks")]
fn errors_change_nothing(#[case] sql: &str, #[case] message: &str) {
    let mut store = store();
    let error = store.execute_sql_mut(sql).unwrap_err().to_string();

    assert!(error.contains(message), "{sql}: {error}");
    assert_eq!(rows(&mut store, ALL), ["1 a 10", "2 b 20"], "{sql}");
}

#[test]
fn upserts_persist_and_roll_back() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("u.mq-db");
    store().save(&db).unwrap();
    let mut store = DocumentStore::open(&db).unwrap();
    let upsert = "INSERT INTO t VALUES ('1', 'a', '99'), ('3', 'c', '30') \
                  ON CONFLICT (id) DO UPDATE SET n = excluded.n";

    store.execute_sql_mut("BEGIN").unwrap();
    store.execute_sql_mut(upsert).unwrap();
    store.execute_sql_mut("ROLLBACK").unwrap();
    assert_eq!(rows(&mut store, ALL), ["1 a 10", "2 b 20"]);

    rows(&mut store, upsert);
    // Only appends rows.
    rows(
        &mut store,
        "INSERT OR IGNORE INTO t VALUES ('4', 'd', '40')",
    );
    rows(&mut store, "REPLACE INTO t VALUES ('2', 'e', '50')");
    drop(store);

    let mut store = DocumentStore::open(&db).unwrap();
    assert_eq!(
        rows(&mut store, ALL),
        ["1 a 99", "2 e 50", "3 c 30", "4 d 40"]
    );
}

#[rstest::rstest]
#[case("INSERT INTO t VALUES ('1')", false)]
#[case("INSERT INTO t VALUES ('1') ON CONFLICT DO NOTHING", true)]
#[case("INSERT OR REPLACE INTO t VALUES ('1')", true)]
#[case("REPLACE INTO t VALUES ('1')", true)]
#[case("INSERT INTO t VALUES ('1') RETURNING *", true)]
#[case("INSERT INTO t VALUES ((SELECT content FROM blocks LIMIT 1))", true)]
#[case(
    "INSERT INTO t VALUES (CASE WHEN EXISTS (SELECT 1 FROM u) THEN '1' END)",
    true
)]
#[case("INSERT INTO t SELECT * FROM u", true)]
#[case("CREATE TABLE u (a TEXT)", false)]
#[case("CREATE TABLE u AS SELECT * FROM t", true)]
#[case("CREATE VIEW v AS SELECT * FROM t", true)]
#[case("DROP TABLE t", false)]
fn statements_that_reveal_rows_need_read_access(#[case] sql: &str, #[case] reads: bool) {
    let parsed = ParsedStatement::parse_single(sql).unwrap();

    assert_eq!(parsed.reads_existing_data(), reads, "{sql}");
}
