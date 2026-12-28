use super::*;

#[rstest::rstest]
#[case("SELECT no_such_function(1)", "no_such_function()")]
#[case("SELECT corr(x, x) FROM (VALUES (1)) t(x)", "corr()")]
#[case("SELECT row_number()", "without OVER")]
#[case(
    "SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY x) OVER () FROM (VALUES (1)) t(x)",
    "percentile_cont()"
)]
#[case("SELECT count(DISTINCT x) OVER () FROM (VALUES (1)) t(x)", "DISTINCT")]
#[case("SELECT upper('a') FILTER (WHERE true)", "FILTER")]
#[case("SELECT rank() FILTER (WHERE true) OVER ()", "FILTER")]
#[case("SELECT upper(DISTINCT 'a')", "DISTINCT")]
#[case("SELECT TOP 1 id FROM documents", "TOP")]
#[case("SELECT id FROM documents FETCH FIRST 1 ROWS ONLY", "FETCH")]
#[case("SELECT id FROM documents FOR UPDATE", "FOR UPDATE")]
#[case("SELECT * FROM documents TABLESAMPLE BERNOULLI (1)", "TABLESAMPLE")]
#[case("SELECT * FROM documents d, LATERAL (SELECT 1) x", "LATERAL")]
#[case("SELECT * REPLACE (1 AS id) FROM documents", "after *")]
#[case("SELECT DATE '2026-01-01'", "expression")]
#[case("SELECT 1 > ANY(SELECT 1)", "expression")]
#[case(
    "SELECT * FROM (SELECT 1 WHERE no_such_function()) t",
    "no_such_function()"
)]
#[case("CREATE VIEW v AS SELECT no_such_function()", "no_such_function()")]
#[case("CREATE MATERIALIZED VIEW v AS SELECT 1", "MATERIALIZED")]
#[case("CREATE TEMP TABLE t (a TEXT)", "CREATE TABLE option")]
#[case("ALTER TABLE t DROP COLUMN a CASCADE", "CASCADE")]
#[case("ALTER TABLE t RENAME TO u", "RENAME")]
#[case("ALTER TABLE t ADD COLUMN a INT UNIQUE", "ADD COLUMN with UNIQUE")]
#[case(
    "ALTER TABLE t ADD COLUMN a INT PRIMARY KEY",
    "ADD COLUMN with PRIMARY KEY"
)]
#[case("ALTER TABLE t ADD COLUMN a INT FIRST", "FIRST")]
#[case("CREATE TABLE t (a INT CHECK (a > 0))", "CHECK")]
#[case("CREATE TABLE t (a TEXT REFERENCES u(id))", "REFERENCES")]
#[case(
    "CREATE TABLE t (a TEXT, FOREIGN KEY (a) REFERENCES u(id))",
    "constraint"
)]
#[case("INSERT OR ABORT INTO t VALUES (1)", "INSERT OR")]
#[case("DROP TABLE t CASCADE", "CASCADE")]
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
