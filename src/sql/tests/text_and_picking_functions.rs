use super::*;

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
#[case("mode(v) OVER ()")]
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
