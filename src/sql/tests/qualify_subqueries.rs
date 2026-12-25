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
#[case("SELECT 1 IN (SELECT * FROM (SELECT 1 AS a, 2 AS b LIMIT 0) AS s)")]
fn an_in_subquery_must_return_one_column(#[case] sql: &str) {
    let err = store().execute_sql_mut(sql).unwrap_err().to_string();

    assert!(err.contains("one column"), "{sql}: {err}");
}

#[rstest::rstest]
#[case::derived("SELECT 1 NOT IN (SELECT * FROM (SELECT 1 AS k LIMIT 0) AS s)", "true")]
#[case::derived_in("SELECT 1 IN (SELECT * FROM (SELECT 1 AS k LIMIT 0) AS s)", "false")]
#[case::qualified_wildcard(
    "SELECT 1 NOT IN (SELECT s.* FROM (SELECT 1 AS k LIMIT 0) AS s)",
    "true"
)]
#[case::renamed("SELECT 1 NOT IN (SELECT * FROM (SELECT 1 LIMIT 0) AS s (k))", "true")]
#[case::nested(
    "SELECT 1 NOT IN (SELECT * FROM (SELECT * FROM (SELECT 1 AS k LIMIT 0) AS a) AS b)",
    "true"
)]
#[case::cte(
    "WITH c AS (SELECT 1 AS k LIMIT 0) SELECT 1 NOT IN (SELECT * FROM c)",
    "true"
)]
#[case::view("SELECT 1 NOT IN (SELECT * FROM empty_view)", "true")]
#[case::table("SELECT 1 NOT IN (SELECT * FROM empty_table)", "true")]
fn an_empty_wildcard_subquery_keeps_its_column(#[case] sql: &str, #[case] expected: &str) {
    let mut store = store();
    store
        .execute_sql_mut("CREATE VIEW empty_view AS SELECT k FROM t WHERE k > 9")
        .unwrap();
    store
        .execute_sql_mut("CREATE TABLE empty_table (k INTEGER)")
        .unwrap();

    assert_eq!(
        store.execute_sql_mut(sql).unwrap().text_rows(),
        [[expected]],
        "{sql}"
    );
}

#[rstest::rstest]
#[case::like("SELECT 1 AS a QUALIFY 'abc' LIKE 'a%' ESCAPE (SELECT NULL)")]
#[case::not_like("SELECT 1 AS a QUALIFY 'abc' NOT LIKE 'x%' ESCAPE (SELECT NULL)")]
#[case::ilike("SELECT 1 AS a QUALIFY 'abc' ILIKE 'A%' ESCAPE (SELECT NULL)")]
#[case::no_rows("SELECT 1 AS a QUALIFY 'abc' LIKE 'a%' ESCAPE (SELECT esc FROM s WHERE esc = '?')")]
#[case::ilike_no_rows(
    "SELECT 1 AS a QUALIFY 'abc' ILIKE 'a%' ESCAPE (SELECT esc FROM s WHERE esc = '?')"
)]
#[case::literal("SELECT k FROM t WHERE 'abc' LIKE 'a%' ESCAPE NULL")]
#[case::similar_to("SELECT k FROM t WHERE 'abc' SIMILAR TO 'a%' ESCAPE NULL")]
fn a_null_escape_makes_the_predicate_unknown(#[case] sql: &str) {
    let rows = store().execute_sql_mut(sql).unwrap().text_rows();

    assert!(rows.is_empty(), "{sql}: {rows:?}");
}

#[test]
fn an_escape_is_read_from_each_row() {
    let rows = store()
        .execute_sql_mut(
            "SELECT esc, 'a%' LIKE 'a!%' ESCAPE esc FROM \
             (VALUES ('!'), ('?'), (NULL)) AS v (esc)",
        )
        .unwrap()
        .text_rows();

    assert_eq!(rows, [["!", "true"], ["?", "false"], ["NULL", "NULL"]]);
}

#[rstest::rstest]
#[case::window_operand("SELECT 1 AS k QUALIFY first_value(k) OVER () = 2", &["2"])]
#[case::window_order("SELECT 1 AS k QUALIFY sum(1) OVER (ORDER BY k) = k", &["1", "2"])]
#[case::predicate_alias("SELECT 1 AS k QUALIFY k = 1", &["1", "2"])]
#[case::both("SELECT 1 AS k QUALIFY first_value(k) OVER () = 2 AND k = 1", &["2"])]
#[case::dotted_alias("SELECT 1 AS \"report.k\" QUALIFY k = 2", &["2"])]
#[case::full_dotted_alias("SELECT 1 AS \"report.k\" QUALIFY \"REPORT.K\" = 1", &["1", "2"])]
fn qualify_names_bind_to_aliases_or_the_outer_row(
    #[case] subquery: &str,
    #[case] expected: &[&str],
) {
    let sql = format!("SELECT k FROM t WHERE EXISTS ({subquery}) ORDER BY k");
    let rows = store().execute_sql_mut(&sql).unwrap().text_rows();

    assert_eq!(rows.concat(), expected, "{sql}");
}

#[rstest::rstest]
#[case("SELECT *, 1 AS x")]
#[case("SELECT j.*, 1 AS x")]
fn a_wildcard_over_unknown_columns_is_not_checked(#[case] select: &str) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("empty.json");
    std::fs::write(&path, "").unwrap();
    let sql = format!(
        "SELECT k FROM ({select} FROM read_json('{}') AS j) AS s",
        path.display()
    );

    assert!(store().execute_sql_mut(&sql).unwrap().rows.is_empty());
}

#[rstest::rstest]
#[case::window_operand("SELECT 1 AS k FROM u QUALIFY first_value(k) OVER () = 2", &["2"])]
#[case::dotted_alias("SELECT 1 AS \"report.k\" FROM u QUALIFY k = 2", &["2"])]
#[case::predicate_alias("SELECT 1 AS k FROM u QUALIFY k = 1", &["1", "2"])]
#[case::filter("SELECT 1 AS k FROM u WHERE k = 2", &["2"])]
#[case::join_filter("SELECT 1 AS k FROM u JOIN u AS w ON u.z = w.z WHERE k = 2", &["2"])]
#[case::nested("SELECT 1 AS k FROM u WHERE EXISTS (SELECT 1 FROM u WHERE k = 2)", &["2"])]
#[case::inner_column("SELECT 1 AS k FROM (VALUES (7)) AS v (k) WHERE k = 7", &["1", "2"])]
#[case::set_operation(
    "SELECT 1 AS k FROM u WHERE k = 2 UNION ALL SELECT 1 AS k FROM u WHERE k = 5",
    &["2"]
)]
fn an_alias_over_a_from_does_not_hide_the_outer_column(
    #[case] subquery: &str,
    #[case] expected: &[&str],
) {
    let mut store = store();
    store.execute_sql_mut("CREATE TABLE u (z INTEGER)").unwrap();
    store.execute_sql_mut("INSERT INTO u VALUES (9)").unwrap();
    let sql = format!("SELECT k FROM t WHERE EXISTS ({subquery}) ORDER BY k");
    let rows = store.execute_sql_mut(&sql).unwrap().text_rows();

    assert_eq!(rows.concat(), expected, "{sql}");
}

#[rstest::rstest]
#[case::projection("SELECT n AS k FROM v WHERE n = k", &["1", "2"])]
#[case::order_alias("SELECT -n AS k FROM v ORDER BY k LIMIT 1", &["-2", "-2"])]
#[case::order_expression("SELECT n AS k FROM v ORDER BY abs(n - k) LIMIT 1", &["1", "2"])]
#[case::order_dotted("SELECT n AS \"report.k\" FROM v ORDER BY abs(n - k) LIMIT 1", &["1", "2"])]
#[case::distinct_on("SELECT DISTINCT ON (k) n * 0 AS k FROM v", &["0", "0"])]
fn only_clauses_that_read_aliases_prefer_them(#[case] subquery: &str, #[case] expected: &[&str]) {
    let mut store = store();
    store.execute_sql_mut("CREATE TABLE v (n INTEGER)").unwrap();
    store
        .execute_sql_mut("INSERT INTO v VALUES (1), (2)")
        .unwrap();
    let sql = format!("SELECT ({subquery}) FROM t ORDER BY k");
    let rows = store.execute_sql_mut(&sql).unwrap().text_rows();

    assert_eq!(rows.concat(), expected, "{sql}");
}
