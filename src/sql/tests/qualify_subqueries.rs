use super::*;

fn store() -> DocumentStore {
    let mut store = DocumentStore::new();

    for sql in [
        "CREATE TABLE t (k INTEGER)",
        "INSERT INTO t VALUES (1), (2)",
        "CREATE TABLE s (esc TEXT)",
        "INSERT INTO s VALUES ('!')",
    ] {
        store.execute_sql_mut(sql).unwrap();
    }

    store
}

#[rstest::rstest]
#[case::like_escape("SELECT k FROM t QUALIFY 'a%' LIKE 'a!%' ESCAPE (SELECT esc FROM s) ORDER BY k", &["1", "2"])]
#[case::ilike_escape("SELECT k FROM t QUALIFY 'A%' ILIKE 'a!%' ESCAPE (SELECT esc FROM s) ORDER BY k", &["1", "2"])]
#[case::where_escape("SELECT k FROM t WHERE 'a%' LIKE 'a!%' ESCAPE (SELECT esc FROM s) ORDER BY k", &["1", "2"])]
#[case::local_alias("SELECT 1 AS a QUALIFY 1 IN (SELECT 1 AS n QUALIFY n = 1)", &["1"])]
#[case::window_order("SELECT k FROM t QUALIFY row_number() OVER (ORDER BY k, (SELECT 1)) = 1", &["1"])]
#[case::window_partition("SELECT k FROM t QUALIFY row_number() OVER (PARTITION BY (SELECT 1) ORDER BY k) = 1", &["1"])]
fn qualify_subqueries_are_resolved(#[case] sql: &str, #[case] expected: &[&str]) {
    let rows: Vec<String> = store()
        .execute_sql_mut(sql)
        .unwrap()
        .text_rows()
        .into_iter()
        .map(|row| row.join(","))
        .collect();

    assert_eq!(rows, expected, "{sql}");
}

#[rstest::rstest]
#[case("SELECT 1 AS a QUALIFY 1 IN (SELECT 1, 2)")]
#[case("SELECT 1 AS a QUALIFY 1 IN (SELECT k, k FROM t WHERE k > 9)")]
#[case("SELECT k FROM t WHERE k IN (SELECT 1, 2)")]
fn an_in_subquery_must_return_one_column(#[case] sql: &str) {
    let err = store().execute_sql_mut(sql).unwrap_err().to_string();

    assert!(err.contains("one column"), "{sql}: {err}");
}
