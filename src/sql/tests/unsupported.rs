use super::*;

#[rstest::rstest]
#[case("SELECT no_such_function(1)", "no_such_function()")]
#[case("SELECT median(x) FROM (VALUES (1)) t(x)", "median()")]
#[case("SELECT random()", "random()")]
#[case("SELECT row_number()", "without OVER")]
#[case("SELECT median(x) OVER () FROM (VALUES (1)) t(x)", "median()")]
#[case("SELECT count(*) FILTER (WHERE false)", "FILTER")]
#[case("SELECT sum(DISTINCT x) FROM (VALUES (1)) t(x)", "DISTINCT")]
#[case(
    "SELECT string_agg(x, ',' ORDER BY x) FROM (VALUES ('a')) t(x)",
    "ORDER BY"
)]
#[case("SELECT DISTINCT ON (id) id FROM documents", "DISTINCT ON")]
#[case("SELECT TOP 1 id FROM documents", "TOP")]
#[case("SELECT id FROM documents FETCH FIRST 1 ROWS ONLY", "FETCH")]
#[case("SELECT id FROM documents FOR UPDATE", "FOR UPDATE")]
#[case("SELECT * FROM documents TABLESAMPLE BERNOULLI (1)", "TABLESAMPLE")]
#[case("SELECT * FROM documents d, LATERAL (SELECT 1) x", "LATERAL")]
#[case(
    "SELECT * FROM documents a RIGHT JOIN documents b ON true",
    "join type"
)]
#[case("SELECT * FROM documents a FULL JOIN documents b ON true", "join type")]
#[case("SELECT * FROM documents a JOIN documents b USING (id)", "USING")]
#[case("SELECT * FROM documents a NATURAL JOIN documents b", "NATURAL")]
#[case("SELECT * EXCLUDE (id) FROM documents", "after *")]
#[case("SELECT now() - INTERVAL '1 day'", "INTERVAL")]
#[case("SELECT DATE '2026-01-01'", "expression")]
#[case("SELECT 1 = ANY(SELECT 1)", "expression")]
#[case(
    "SELECT * FROM (SELECT 1 WHERE no_such_function()) t",
    "no_such_function()"
)]
#[case("CREATE VIEW v AS SELECT no_such_function()", "no_such_function()")]
#[case("CREATE MATERIALIZED VIEW v AS SELECT 1", "MATERIALIZED")]
#[case("CREATE TEMP TABLE t (a TEXT)", "CREATE TABLE option")]
#[case("CREATE TABLE t (a TEXT DEFAULT 'x')", "DEFAULT")]
#[case("CREATE TABLE t (a INT CHECK (a > 0))", "CHECK")]
#[case("CREATE TABLE t (a TEXT REFERENCES u(id))", "REFERENCES")]
#[case(
    "CREATE TABLE t (a TEXT, FOREIGN KEY (a) REFERENCES u(id))",
    "constraint"
)]
#[case("INSERT INTO t VALUES (1) RETURNING *", "RETURNING")]
#[case("INSERT INTO t VALUES (1) ON CONFLICT DO NOTHING", "ON CONFLICT")]
#[case("INSERT OR IGNORE INTO t VALUES (1)", "INSERT OR")]
#[case("DROP TABLE t CASCADE", "CASCADE")]
#[case("ROLLBACK TO SAVEPOINT s", "SAVEPOINT")]
fn unimplemented_sql_is_an_error(#[case] sql: &str, #[case] expected: &str) {
    let store = DocumentStore::new();
    let err = SqlEngine::new(&store)
        .unwrap()
        .execute(sql)
        .unwrap_err()
        .to_string();
    assert!(err.contains("unsupported"), "{sql}: {err}");
    assert!(err.contains(expected), "{sql}: {err}");
}
