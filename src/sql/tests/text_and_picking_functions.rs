use super::*;
use crate::sql::ParsedStatement;

fn run(sql: &str) -> Result<Vec<String>, String> {
    let mut store = DocumentStore::new();
    store.add_str("# A B\n\nsee\n").unwrap();
    SqlEngine::new(&store)
        .unwrap()
        .execute(sql)
        .map(|out| out.text_rows().iter().map(|r| r.join(" | ")).collect())
        .map_err(|e| e.to_string())
}

const ROWS: &str = "(SELECT 'a' AS g, 'x' AS v, 3 AS k UNION ALL SELECT 'a', 'y', 1 \
    UNION ALL SELECT 'a', 'y', 3 UNION ALL SELECT 'a', NULL, NULL UNION ALL SELECT 'b', NULL, 2) t";

#[rstest::rstest]
#[case("max_by(v, k)", &["x", "NULL"])]
#[case("min_by(v, k)", &["y", "NULL"])]
#[case("any_value(v)", &["x", "NULL"])]
#[case("mode(v)", &["y", "NULL"])]
#[case("mode(k)", &["3", "2"])]
#[case("max_by(v, k) FILTER (WHERE k < 3)", &["y", "NULL"])]
#[case("percentile_cont(0.5) WITHIN GROUP (ORDER BY k)", &["3", "2"])]
#[case("percentile_cont(0.25) WITHIN GROUP (ORDER BY k)", &["2", "2"])]
#[case("percentile_cont(0.25) WITHIN GROUP (ORDER BY k DESC)", &["3", "2"])]
#[case("percentile_cont(1) WITHIN GROUP (ORDER BY v)", &["NULL", "NULL"])]
fn picking_aggregates(#[case] expr: &str, #[case] expected: &[&str]) {
    let sql = format!("SELECT {expr} FROM {ROWS} GROUP BY g ORDER BY g");
    assert_eq!(run(&sql).unwrap(), expected, "{sql}");
}

#[rstest::rstest]
#[case("max_by(v)")]
#[case("max_by(DISTINCT v, k)")]
#[case("percentile_cont(0.5)")]
#[case("percentile_cont(2) WITHIN GROUP (ORDER BY k)")]
#[case("percentile_cont(k) WITHIN GROUP (ORDER BY k)")]
#[case("percentile_cont(0.5) WITHIN GROUP (ORDER BY k, v)")]
#[case("sum(k) WITHIN GROUP (ORDER BY k)")]
#[case("percentile_cont(0.5) WITHIN GROUP (ORDER BY k) OVER ()")]
fn bad_aggregate_calls_are_errors(#[case] expr: &str) {
    assert!(
        run(&format!("SELECT {expr} FROM {ROWS}")).is_err(),
        "{expr}"
    );
}

#[rstest::rstest]
#[case("regexp_count('aXaXa', 'a')", "3")]
#[case("regexp_count('a', '(')", "NULL")]
#[case("regexp_extract_all('a1 b22', '[0-9]+')", r#"["1","22"]"#)]
#[case("regexp_extract_all('a1 b22', '([a-z])[0-9]', 1)", r#"["a","b"]"#)]
#[case("regexp_extract_all('a', 'z')", "[]")]
#[case(
    "regexp_extract_all('a1 2 b3', '([a-z])?[0-9]+', 1)",
    r#"["a",null,"b"]"#
)]
#[case("regexp_extract_all('a', 'a', 1)", "NULL")]
#[case("string_to_array('a,\"b\",', ',')", r#"["a","\"b\"",""]"#)]
#[case("string_to_array('ab', '')", r#"["ab"]"#)]
#[case("string_to_array('', ',')", "[]")]
#[case("string_to_array(NULL, ',')", "NULL")]
#[case("word_count('## Hello, don''t stop - now')", "4")]
#[case("word_count('日本語のtext。')", "5")]
#[case("word_count('')", "0")]
#[case("slugify(' Hello, World_2 -- 日本 ')", "hello-world_2----日本")]
#[case("slugify(NULL)", "NULL")]
fn text_functions(#[case] expr: &str, #[case] expected: &str) {
    assert_eq!(
        run(&format!("SELECT {expr}")).unwrap(),
        [expected],
        "{expr}"
    );
}

#[rstest::rstest]
#[case("max_by(v, k)", "(false, 'a'), (true, 'b')", "b")]
#[case("min_by(v, k)", "(true, 'b'), (false, 'a')", "a")]
#[case("max(k)", "(false, 'a'), (true, 'b')", "true")]
fn boolean_keys_are_ordered(#[case] expr: &str, #[case] rows: &str, #[case] expected: &str) {
    let sql = format!("SELECT {expr} FROM (VALUES {rows}) AS t(k, v)");
    assert_eq!(run(&sql).unwrap(), [expected], "{sql}");
}

#[test]
fn a_volatile_group_key_is_evaluated_once_per_row() {
    let numbers: Vec<String> = (0..200).map(|n| format!("({n})")).collect();
    let sql = format!(
        "SELECT 'g', random() < 0.5 FROM (VALUES {}) AS t(n) GROUP BY 1, 2",
        numbers.join(", ")
    );

    // A key shown differently from the one grouped by repeats a bucket.
    for _ in 0..20 {
        let mut buckets = run(&sql).unwrap();
        buckets.sort();
        buckets.dedup();
        assert_eq!(buckets.len(), 2, "{sql}");
    }
}

#[test]
fn a_missing_percentile_column_is_an_error() {
    let err =
        run("SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY typo) FROM (VALUES (10)) AS t(x)")
            .unwrap_err();
    assert!(err.contains("typo"), "{err}");
}

#[rstest::rstest]
#[case(serde_json::json!(0.5), Some("15"))]
#[case(serde_json::json!(1), Some("20"))]
#[case(serde_json::json!(2), None)]
#[case(serde_json::json!("0.5"), None)]
#[case(serde_json::json!(null), None)]
fn a_percentile_fraction_can_be_bound(
    #[case] param: serde_json::Value,
    #[case] expected: Option<&str>,
) {
    let sql =
        "SELECT percentile_cont($1) WITHIN GROUP (ORDER BY x) FROM (VALUES (10), (20)) AS t(x)";
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let parsed = ParsedStatement::parse(sql).unwrap();
    assert!(engine.execute_parsed(&parsed).is_err());

    let out = engine.execute_parsed(&parsed.bind(&[param]).unwrap());
    assert_eq!(
        out.ok().map(|o| o.text_rows()[0][0].clone()).as_deref(),
        expected
    );
}

#[rstest]
#[case::bound_too_large("$1", "[95]")]
#[case::bound_null("$1", "[null]")]
#[case::unbound("$1", "")]
fn a_view_never_saves_an_invalid_percentile(#[case] fraction: &str, #[case] params: &str) {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE TABLE t (x INTEGER)").unwrap();
    // The table is empty, so the filter's subquery never runs.
    let mut stmt = ParsedStatement::parse(&format!(
        "CREATE VIEW v AS SELECT x FROM t WHERE EXISTS (SELECT percentile_cont({fraction}) \
         WITHIN GROUP (ORDER BY s.x) FROM t AS s WHERE s.x = t.x)"
    ))
    .unwrap();

    if !params.is_empty() {
        stmt = stmt
            .bind(&serde_json::from_str::<Vec<_>>(params).unwrap())
            .unwrap();
    }

    assert!(engine.execute_parsed(&stmt).is_err());
    assert!(engine.execute("SELECT * FROM v").is_err());
}
