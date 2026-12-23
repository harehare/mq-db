use super::*;

fn run(store: &DocumentStore, sql: &str) -> Vec<String> {
    SqlEngine::new(store)
        .unwrap()
        .execute(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .text_rows()
        .iter()
        .map(|r| r.join(" | "))
        .collect()
}

#[rstest::rstest]
#[case::function("SELECT (SELECT lower FROM (SELECT lower('A')) t) FROM r", "a")]
#[case::other_expression("SELECT (SELECT col0 FROM (SELECT 1 + 1) t) FROM r", "2")]
#[case::view("SELECT (SELECT lower FROM v) FROM r", "a")]
fn an_unaliased_inner_column_shadows_the_outer_one(#[case] sql: &str, #[case] expected: &str) {
    let store = DocumentStore::new();
    run(&store, "CREATE TABLE r (lower TEXT, col0 TEXT)");
    run(&store, "INSERT INTO r VALUES ('z', 'z')");
    run(&store, "CREATE VIEW v AS SELECT lower('A')");
    assert_eq!(run(&store, sql), [expected], "{sql}");
}

#[test]
fn a_csv_subquery_reads_the_columns_of_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("items.csv");
    std::fs::write(&path, "title\nFrom file\n").unwrap();
    let store = DocumentStore::new();
    run(&store, "CREATE TABLE reports (title TEXT)");
    run(&store, "INSERT INTO reports VALUES ('From table')");
    let sql = format!(
        "SELECT (SELECT title FROM read_csv('{}')) FROM reports",
        path.display()
    );
    assert_eq!(run(&store, &sql), ["From file"]);
}

#[test]
fn a_column_the_inner_source_lacks_is_read_from_the_outer_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("items.csv");
    std::fs::write(&path, "\"a\nb\",title\n1,t\n").unwrap();
    let store = DocumentStore::new();
    run(&store, "CREATE TABLE r (x INT)");
    run(&store, "INSERT INTO r VALUES (7)");

    for sql in [
        "SELECT (SELECT x FROM (SELECT (SELECT 1)) AS t) FROM r".to_string(),
        format!(
            "SELECT (SELECT x FROM read_csv('{}')) FROM r",
            path.display()
        ),
    ] {
        assert_eq!(run(&store, &sql), ["7"], "{sql}");
    }
}

#[rstest::rstest]
#[case::scalar(
    "SELECT CASE WHEN o.n > 0 THEN (SELECT (SELECT s.m) FROM s WHERE s.m = o.n) \
     ELSE row_number() OVER (ORDER BY o.n) END FROM r o",
    "1"
)]
#[case::exists(
    "SELECT CASE WHEN EXISTS (SELECT 1 FROM s WHERE s.m = (SELECT o.n)) THEN 'y' \
     ELSE CAST(row_number() OVER (ORDER BY o.n) AS TEXT) END FROM r o",
    "y"
)]
#[case::in_list(
    "SELECT CASE WHEN o.n IN (SELECT (SELECT s.m) FROM s) THEN 'y' \
     ELSE CAST(row_number() OVER (ORDER BY o.n) AS TEXT) END FROM r o",
    "y"
)]
fn a_window_expression_keeps_nested_subqueries_together(#[case] sql: &str, #[case] expected: &str) {
    let store = DocumentStore::new();
    run(&store, "CREATE TABLE r (n INT)");
    run(&store, "CREATE TABLE s (m INT)");
    run(&store, "INSERT INTO r VALUES (1)");
    run(&store, "INSERT INTO s VALUES (1)");
    assert_eq!(run(&store, sql), [expected], "{sql}");
}

#[rstest::rstest]
#[case::first_item(
    "SELECT unnest.unnest FROM UNNEST('[[7,8]]') \
     WHERE EXISTS (SELECT 1 FROM UNNEST(unnest.unnest))",
    &["[7,8]"]
)]
#[case::bare_name(
    "SELECT x FROM UNNEST('[[7,8]]') AS o(x) \
     WHERE EXISTS (SELECT 1 FROM UNNEST(x) AS i(x))",
    &["[7,8]"]
)]
#[case::after_another_item(
    "SELECT unnest.unnest FROM UNNEST('[[7,8]]') \
     WHERE EXISTS (SELECT 1 FROM UNNEST('[0]') AS a(z), UNNEST(unnest.unnest) WHERE unnest.unnest = 8)",
    &["[7,8]"]
)]
#[case::preceding_item_wins(
    "SELECT unnest.unnest FROM UNNEST('[[7,8]]') \
     WHERE EXISTS (SELECT 1 FROM UNNEST('[[]]'), UNNEST(unnest.unnest) AS i(y))",
    &[]
)]
fn an_inner_unnest_reads_the_outer_one_in_its_argument(
    #[case] sql: &str,
    #[case] expected: &[&str],
) {
    assert_eq!(run(&DocumentStore::new(), sql), expected, "{sql}");
}
