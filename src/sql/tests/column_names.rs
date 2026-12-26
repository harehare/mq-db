//! Names that hold a dot, qualifiers, and names no column has.

use super::*;
use rstest::rstest;

fn run(sql: &str) -> Result<QueryOutput, crate::MqdbError> {
    SqlEngine::new(&DocumentStore::new()).unwrap().execute(sql)
}

fn json(sql: &str) -> String {
    let out = run(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let rows: Vec<String> = out.text_rows().iter().map(|r| r.join(",")).collect();
    format!("{}: {}", out.columns.join(","), rows.join(" "))
}

#[rstest]
#[case::another_alias_is_a_longer_prefix(
    r#"SELECT * EXCLUDE ("b.id") FROM (VALUES (1)) AS a("b.id") CROSS JOIN (VALUES (2)) AS "a.b"(tag)"#,
    "tag: 2"
)]
#[case::merged_key(
    r#"SELECT * EXCLUDE ("p.id") FROM (VALUES (1, 2)) AS l("p.id", x) JOIN (VALUES (1, 3)) AS r("p.id", y) USING ("p.id")"#,
    "x,y: 2,3"
)]
#[case::merged_key_keeps_its_name(
    r#"SELECT * FROM (VALUES (1, 2)) AS l("p.id", x) JOIN (VALUES (1, 3)) AS r("p.id", y) USING ("p.id")"#,
    "p.id,x,y: 1,2,3"
)]
#[case::natural_join_compares_whole_names(
    r#"SELECT * FROM (VALUES (1)) AS l("p.id") NATURAL JOIN (VALUES (2)) AS r("q.id")"#,
    "p.id,q.id: 1,2"
)]
#[case::star_of_a_shorter_alias(
    r#"SELECT a.* FROM (VALUES (1)) AS a(x) CROSS JOIN (VALUES (2)) AS "a.b"(tag)"#,
    "x: 1"
)]
#[case::star_of_a_longer_alias(
    r#"SELECT "a.b".* FROM (VALUES (1)) AS a("b.id") CROSS JOIN (VALUES (2)) AS "a.b"(tag)"#,
    "tag: 2"
)]
#[case::same_last_part(
    r#"SELECT "q.id" FROM (VALUES (1, 2)) AS l("p.id", "q.id")"#,
    "q.id: 2"
)]
#[case::where_same_last_part(
    r#"SELECT "p.id" FROM (VALUES (1, 2)) AS l("p.id", "q.id") WHERE "q.id" = 2"#,
    "p.id: 1"
)]
#[case::pruned_join(
    r#"SELECT "q.id" FROM (VALUES (1, 2)) AS l("p.id", "q.id") JOIN (VALUES (1)) AS r(k) ON l."p.id" = r.k"#,
    "q.id: 2"
)]
#[case::qualified_name_in_one_pair_of_quotes(
    r#"SELECT "l.x" AS x FROM (VALUES (1)) AS l(x)"#,
    "x: 1"
)]
#[case::three_way_using(
    "SELECT * FROM (VALUES (1, 2)) a(id, x) JOIN (VALUES (1, 3)) b(id, y) USING (id) \
     JOIN (VALUES (1, 4)) c(id, z) USING (id)",
    "id,x,y,z: 1,2,3,4"
)]
#[case::using_keeps_both_sources(
    "SELECT a.id, b.id FROM (VALUES (1)) a(id) LEFT JOIN (VALUES (2)) b(id) USING (id)",
    "id,id: 1,NULL"
)]
fn a_dot_in_a_name_is_not_a_qualifier(#[case] sql: &str, #[case] expected: &str) {
    assert_eq!(json(sql), expected, "{sql}");
}

#[rstest]
#[case(r#"SELECT "z.id" FROM (VALUES (1)) AS l("p.id")"#, "z.id")]
#[case(r#"SELECT id FROM (VALUES (1)) AS l("p.id")"#, "id")]
#[case("SELECT z.x FROM (VALUES (1)) AS t(x)", "z.x")]
#[case("SELECT nope", "nope")]
#[case("SELECT (SELECT nope) FROM (VALUES (1)) AS t(x)", "nope")]
#[case(
    "SELECT x FROM (VALUES (1)) AS t(x) WHERE x IS DISTINCT FROM nope",
    "nope"
)]
#[case("SELECT x FROM (VALUES (1)) AS t(x) WHERE nope ILIKE 'a'", "nope")]
#[case("SELECT x FROM (VALUES (1)) AS t(x) WHERE nope IS TRUE", "nope")]
#[case("SELECT x FROM (VALUES (1)) AS t(x) QUALIFY nope = 1", "nope")]
#[case(
    "SELECT row_number() OVER (ORDER BY nope) FROM (VALUES (1)) AS t(x)",
    "nope"
)]
#[case(
    "SELECT row_number() OVER w FROM (VALUES (1)) AS t(x) WINDOW w AS (PARTITION BY nope)",
    "nope"
)]
#[case(
    "SELECT count(*) FROM (VALUES (1)) AS t(x) HAVING nope IS NULL",
    "nope"
)]
#[case("SELECT count(*) FROM (VALUES (1)) AS t(x) ORDER BY nope", "nope")]
#[case(
    "SELECT a.x FROM (VALUES (1)) AS a(x) JOIN (VALUES (1)) AS b(x) ON a.nope = b.x",
    "a.nope"
)]
#[case("SELECT value FROM generate_series(1, nope)", "nope")]
#[case("SELECT unnest FROM UNNEST(nope)", "nope")]
#[case(
    "SELECT value FROM (VALUES (1)) AS t(x) CROSS JOIN generate_series(1, t.nope)",
    "t.nope"
)]
fn unknown_columns_are_errors(#[case] sql: &str, #[case] name: &str) {
    let error = run(sql).unwrap_err().to_string();
    assert!(
        error.contains(&format!("unknown column: {name}")),
        "{sql}: {error}"
    );
}

#[test]
fn the_star_of_an_unknown_table_is_an_error() {
    let error = run("SELECT nope.* FROM (VALUES (1)) AS t(x)").unwrap_err();
    assert!(error.to_string().contains("unknown table: nope"), "{error}");
}

#[rstest]
#[case(
    "SELECT count(*) AS n FROM (VALUES (1)) AS t(x) HAVING n > 0 ORDER BY n",
    "n: 1"
)]
#[case("SELECT count(*) FROM (VALUES (1)) AS t(x) ORDER BY count", "count: 1")]
#[case(
    "SELECT x, count(*) FROM (VALUES (1)) AS t(x) GROUP BY t.x ORDER BY t.x",
    "x,count: 1,1"
)]
#[case(
    "SELECT T.X, count(*) FROM (VALUES (1)) AS t(x) GROUP BY x HAVING t.x = 1",
    "X,count: 1,1"
)]
#[case(
    "SELECT x + 1 AS y, count(*) FROM (VALUES (1), (1)) AS t(x) GROUP BY t.x + 1",
    "y,count: 2,2"
)]
#[case(
    "SELECT x, count(*) AS n FROM (VALUES (1), (1), (2)) AS t(x) GROUP BY x HAVING n > 1",
    "x,n: 1,2"
)]
#[case::the_grouped_column_goes_first(
    "SELECT -x AS x FROM (VALUES (1), (2)) AS t(x) GROUP BY t.x HAVING x > 1",
    "x: -2"
)]
#[case::an_aggregate_reads_its_input(
    "SELECT sum(x) AS x FROM (VALUES (1), (2)) AS t(x) HAVING sum(x) = 3 AND x = 3",
    "x: 3"
)]
#[case::inside_an_expression(
    "SELECT x, count(*) AS n FROM (VALUES (1), (2), (2)) AS t(x) GROUP BY x ORDER BY n * -1",
    "x,n: 2,2 1,1"
)]
#[case::by_the_name_of_a_call(
    "SELECT x, count(*) FROM (VALUES (1), (2), (2)) AS t(x) GROUP BY x ORDER BY count DESC",
    "x,count: 2,2 1,1"
)]
fn aggregate_clauses_may_name_outputs(#[case] sql: &str, #[case] expected: &str) {
    assert_eq!(json(sql), expected, "{sql}");
}

#[rstest]
#[case("1", "(SELECT 3)", "1 2 3")]
#[case("(SELECT 2)", "(SELECT max(v) FROM (VALUES (3)) AS m(v))", "2 3")]
#[case("1", "(SELECT 3 WHERE false)", "")]
fn series_bounds_may_be_subqueries(#[case] from: &str, #[case] to: &str, #[case] expected: &str) {
    let sql = format!("SELECT value FROM generate_series({from}, {to})");
    assert_eq!(json(&sql), format!("value: {expected}"));
}

/// An uncorrelated subquery next to a column of the left row.
#[test]
fn series_bounds_are_read_from_each_row() {
    let sql = "SELECT x, count(*) FROM (VALUES (1), (2), (5)) AS t(x) \
               CROSS JOIN generate_series(1, (SELECT 1) + t.x) GROUP BY x ORDER BY x";
    assert_eq!(json(sql), "x,count: 1,2 2,3 5,6");
}

#[test]
fn aggregates_cannot_be_series_bounds() {
    let error = run("SELECT value FROM generate_series(1, sum(3))").unwrap_err();
    assert!(error.to_string().contains("not allowed in FROM"), "{error}");
}

#[test]
fn errors_do_not_echo_a_long_value() {
    let error = run("SELECT * FROM json_each(repeat('é', 100000))").unwrap_err();
    assert!(error.to_string().len() < 400, "{}", error.to_string().len());
}

#[rstest]
#[case("DELETE FROM t WHERE nope IS NULL")]
#[case("DELETE FROM t WHERE nope IS DISTINCT FROM 1")]
#[case("DELETE FROM t WHERE z.a IS NOT NULL")]
#[case("DELETE FROM t WHERE (SELECT nope) IS NULL")]
#[case("UPDATE t SET b = nope")]
#[case("UPDATE t SET b = 'z' WHERE nope IS NULL")]
#[case("UPDATE t SET b = 'z' RETURNING nope")]
fn a_misspelled_column_changes_no_row(#[case] sql: &str) {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE TABLE t (a TEXT, b TEXT)").unwrap();
    engine
        .execute("INSERT INTO t VALUES ('1', 'x'), ('2', 'y')")
        .unwrap();
    let error = engine.execute(sql).unwrap_err().to_string();
    assert!(error.contains("unknown column"), "{sql}: {error}");
    let rows = engine.execute("SELECT * FROM t").unwrap().text_rows();
    assert_eq!(rows, [["1", "x"], ["2", "y"]], "{sql}");
}

#[rstest]
#[case("DELETE FROM t WHERE a = (SELECT max(a) FROM t)", &["1", "2"])]
#[case("DELETE FROM t AS o WHERE EXISTS (SELECT 1 FROM u WHERE u.k = o.a)", &["2", "3"])]
#[case("DELETE FROM t WHERE a IN (SELECT k FROM u)", &["2", "3"])]
#[case("UPDATE t SET a = '9' WHERE t.a = (SELECT min(k) FROM u)", &["2", "3", "9"])]
fn writes_filter_by_subqueries(#[case] sql: &str, #[case] expected: &[&str]) {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    for setup in [
        "CREATE TABLE t (a TEXT)",
        "CREATE TABLE u (k TEXT)",
        "INSERT INTO t VALUES ('1'), ('2'), ('3')",
        "INSERT INTO u VALUES ('1')",
        sql,
    ] {
        engine.execute(setup).unwrap();
    }
    let rows = engine.execute("SELECT a FROM t ORDER BY a").unwrap();
    assert_eq!(rows.text_rows().concat(), expected, "{sql}");
}

#[test]
fn a_file_with_only_a_header_still_has_columns() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.csv");
    std::fs::write(&path, "p.id,q.id\n").unwrap();
    let from = format!("FROM read_csv('{}')", path.display());
    assert_eq!(
        run(&format!("SELECT * {from}")).unwrap().columns,
        ["p.id", "q.id"]
    );
    assert!(run(&format!("SELECT nope {from}")).is_err());
    std::fs::write(&path, "p.id,q.id\n1,2\n3\n").unwrap();
    assert_eq!(json(&format!(r#"SELECT "q.id" {from}"#)), "q.id: 2 NULL");
}

#[rstest]
#[case("SELECT x, y FROM (VALUES (1, 2)) AS t(x, y) GROUP BY x")]
#[case("SELECT count(*) FROM (VALUES (1, 2)) AS t(x, y) GROUP BY x HAVING y > 1")]
#[case("SELECT count(*) FROM (VALUES (1, 2)) AS t(x, y) GROUP BY x ORDER BY y")]
fn ungrouped_columns_are_errors(#[case] sql: &str) {
    let error = run(sql).unwrap_err().to_string();
    assert!(
        error.contains("must appear in the GROUP BY"),
        "{sql}: {error}"
    );
}

#[test]
fn values_may_hold_subqueries_but_no_columns() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE TABLE t (a TEXT, b TEXT)").unwrap();
    engine
        .execute("INSERT INTO t VALUES ((SELECT 5), DEFAULT)")
        .unwrap();
    assert!(engine.execute("INSERT INTO t VALUES (nope, 'x')").is_err());
    let rows = engine.execute("SELECT * FROM t").unwrap().text_rows();
    assert_eq!(rows, [["5", "NULL"]]);
}

#[rstest]
#[case("LIMIT nope")]
#[case("LIMIT 'x'")]
#[case("LIMIT 1.5")]
#[case("LIMIT (SELECT 1)")]
#[case("LIMIT 1 OFFSET nope")]
fn a_limit_that_is_no_integer_is_an_error(#[case] clause: &str) {
    let sql = format!("SELECT x FROM (VALUES (1), (2)) AS t(x) {clause}");
    assert!(run(&sql).is_err(), "{sql}");
}

#[rstest]
#[case("LIMIT 1 + 0", "x: 1")]
#[case("LIMIT NULL", "x: 1 2")]
#[case("LIMIT -1", "x: 1 2")]
#[case("LIMIT 5 OFFSET -1", "x: 1 2")]
fn a_negative_or_null_limit_is_none(#[case] clause: &str, #[case] expected: &str) {
    let sql = format!("SELECT x FROM (VALUES (1), (2)) AS t(x) {clause}");
    assert_eq!(json(&sql), expected, "{sql}");
}
