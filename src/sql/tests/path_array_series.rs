use super::*;

fn run(sql: &str) -> Result<Vec<String>, String> {
    let mut store = DocumentStore::new();
    store.add_str("---\ntags: [b, a]\n---\n\n# A\n").unwrap();
    store.add_str("# B\n").unwrap();
    let out = SqlEngine::new(&store).unwrap().execute(sql);

    out.map(|out| out.text_rows().iter().map(|r| r.join(" | ")).collect())
        .map_err(|e| e.to_string())
}

#[rstest::rstest]
#[case("basename('docs/api/auth.md')", "auth.md")]
#[case("basename('docs/api/auth.md', '.md')", "auth")]
#[case("basename('docs/.md', '.md')", ".md")]
#[case("basename('docs/a.txt', '.md')", "a.txt")]
#[case("basename('docs/api/')", "api")]
#[case("basename('/')", "")]
#[case("basename(NULL)", "NULL")]
#[case("basename('a.md', NULL)", "NULL")]
#[case("dirname('docs/api/auth.md')", "docs/api")]
#[case("dirname('/a.md')", "/")]
#[case("dirname('/')", "/")]
#[case("dirname('a.md')", ".")]
#[case("dirname('')", ".")]
#[case("dirname(NULL)", "NULL")]
#[case("url_encode('a b/日~')", "a%20b%2F%E6%97%A5~")]
#[case("url_encode(NULL)", "NULL")]
#[case("url_decode('a%20b%2F%E6%97%A5+%zz%')", "a b/日+%zz%")]
#[case("url_decode(url_encode('100% & ünï'))", "100% & ünï")]
#[case("url_decode(NULL)", "NULL")]
#[case("array_length('[1,[2,3]]')", "2")]
#[case("array_length('{}')", "NULL")]
#[case(
    "array_distinct('[\"b\",\"a\",\"b\",1,\"1\",null,null]')",
    "[\"b\",\"a\",1,\"1\",null]"
)]
#[case("array_distinct('x')", "NULL")]
#[case(
    "array_sort('[10,9,\"b\",null,\"a\",true]')",
    "[null,true,9,10,\"a\",\"b\"]"
)]
#[case("array_sort('[]')", "[]")]
#[case("array_sort('{}')", "NULL")]
#[case("array_overlaps('[\"a\",\"b\"]', '[\"b\",\"c\"]')", "true")]
#[case("array_overlaps('[\"a\"]', '[\"c\"]')", "false")]
#[case("array_overlaps('[]', '[]')", "false")]
#[case("array_overlaps('[null]', '[null]')", "false")]
#[case("array_overlaps('[1]', NULL)", "NULL")]
#[case("last_day('2024-02-03')", "2024-02-29")]
#[case("last_day('2026-02-03 10:00')", "2026-02-28")]
#[case("last_day('2026-12-31')", "2026-12-31")]
#[case("last_day('nope')", "NULL")]
fn scalar_functions(#[case] expr: &str, #[case] expected: &str) {
    assert_eq!(
        run(&format!("SELECT {expr}")).unwrap(),
        [expected],
        "{expr}"
    );
}

#[rstest::rstest]
#[case("1, 3", &["1", "2", "3"])]
#[case("1, 6, 2", &["1", "3", "5"])]
#[case("3, 1, -1", &["3", "2", "1"])]
#[case("3, 1", &[])]
#[case("1, NULL", &[])]
#[case("9223372036854775806, 9223372036854775807", &["9223372036854775806", "9223372036854775807"])]
#[case("'2026-02-27', '2026-03-01'", &["2026-02-27", "2026-02-28", "2026-03-01"])]
#[case("'2026-01-31', '2026-04-01', 'month'", &["2026-01-31", "2026-02-28", "2026-03-31"])]
#[case("'2026-03-01', '2026-02-01'", &[])]
fn series(#[case] args: &str, #[case] expected: &[&str]) {
    assert_eq!(
        run(&format!("SELECT * FROM generate_series({args})")).unwrap(),
        expected,
        "{args}"
    );
}

#[rstest::rstest]
#[case("generate_series(1)", "usage: generate_series")]
#[case("generate_series(1, 2, 3, 4)", "usage: generate_series")]
#[case("generate_series(1, '2026-01-01')", "usage: generate_series")]
#[case("generate_series('2026-01-01', 'x')", "usage: generate_series")]
#[case(
    "generate_series('2026-01-01', '2026-01-02', 'hour')",
    "usage: generate_series"
)]
#[case("generate_series(1, 2, 0)", "step cannot be 0")]
#[case("generate_series(1, 9000000000000000000)", "more than 1000000 rows")]
fn bad_series_are_errors(#[case] call: &str, #[case] message: &str) {
    let error = run(&format!("SELECT * FROM {call}")).unwrap_err();

    assert!(error.contains(message), "{call}: {error}");
}

#[test]
fn a_series_joins_like_any_table() {
    assert_eq!(
        run("SELECT s.n, d.id FROM generate_series(0, 2) AS s(n) \
             LEFT JOIN documents d ON d.id = s.n ORDER BY s.n")
        .unwrap(),
        ["0 | 0", "1 | 1", "2 | NULL"]
    );
    assert_eq!(
        run("SELECT d.id, g.value FROM documents d, generate_series(0, d.id) g ORDER BY 1, 2")
            .unwrap(),
        ["0 | 0", "1 | 0", "1 | 1"]
    );
}

#[test]
fn a_series_respects_the_row_limit() {
    let store = DocumentStore::new();
    let limits = QueryLimits {
        max_intermediate_rows: Some(10),
        ..QueryLimits::default()
    };
    let engine = SqlEngine::new(&store).unwrap().with_limits(limits);

    assert!(
        engine
            .execute("SELECT * FROM generate_series(1, 10)")
            .is_ok()
    );
    assert!(
        engine
            .execute("SELECT * FROM generate_series(1, 11)")
            .is_err()
    );
}
