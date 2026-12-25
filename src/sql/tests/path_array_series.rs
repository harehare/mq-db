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
#[case("regexp_substr('v1.20', '[0-9]+')", "1")]
#[case("regexp_substr('v', '[0-9]+')", "NULL")]
#[case("regexp_substr(NULL, 'a')", "NULL")]
#[case("md5('')", "d41d8cd98f00b204e9800998ecf8427e")]
#[case("md5('abc')", "900150983cd24fb0d6963f7d28e17f72")]
#[case("md5(NULL)", "NULL")]
#[case("array_position('[\"a\",\"b\",\"b\"]', 'b')", "2")]
#[case("array_position('[1,2]', 2)", "2")]
#[case("array_position('[\"a\"]', 'z')", "NULL")]
#[case("array_position('[\"a\",null]', NULL)", "2")]
#[case("array_position('[\"a\"]', NULL)", "NULL")]
#[case("array_position('{}', 'a')", "NULL")]
#[case("array_append('[\"a\"]', 'b')", "[\"a\",\"b\"]")]
#[case("array_append('[]', 1)", "[1]")]
#[case("array_append('[1]', NULL)", "[1,null]")]
#[case("array_append(NULL, 1)", "NULL")]
#[case("array_slice('[1,2,3,4]', 2, 3)", "[2,3]")]
#[case("array_slice('[1,2,3,4]', -2, -1)", "[3,4]")]
#[case("array_slice('[1,2,3,4]', 0, 99)", "[1,2,3,4]")]
#[case("array_slice('[1,2,3,4]', -99, 1)", "[1]")]
#[case("array_slice('[1,2,3,4]', 3, 2)", "[]")]
#[case("array_slice('[1,2,3,4]', 9, 10)", "[]")]
#[case("array_slice('[1,2]', 1, -9223372036854775807)", "[]")]
#[case("array_slice('[]', 1, 1)", "[]")]
#[case("array_slice('[1]', 1, NULL)", "NULL")]
#[case("array_slice('x', 1, 1)", "NULL")]
#[case("make_date(2024, 2, 29)", "2024-02-29")]
#[case("make_date(2026, 2, 29)", "NULL")]
#[case("make_date(2026, 13, 1)", "NULL")]
#[case("make_date(2026, 1, 0)", "NULL")]
#[case("make_date(0, 1, 1)", "NULL")]
#[case("make_date(2026, 4294967297, 1)", "NULL")]
#[case("make_date(2026, NULL, 1)", "NULL")]
#[case("to_timestamp(0)", "1970-01-01 00:00:00")]
#[case("to_timestamp(NULL)", "NULL")]
#[case(
    "to_char('2026-03-05 14:07:09', 'YYYY/MM/DD HH24:MI:SS')",
    "2026/03/05 14:07:09"
)]
#[case(
    "to_char('2026-03-05 14:07:09', 'yy-mm-dd hh12:mi am')",
    "26-03-05 02:07 pm"
)]
#[case(
    "to_char('2026-03-05', 'YYYY\"年\"FMMM\"月\"FMDD\"日\"')",
    "2026年3月5日"
)]
#[case("to_char('2026-03-05', 'Dy, DD Mon YYYY')", "Thu, 05 Mar 2026")]
#[case("to_char('2026-03-05', 'MONTH.')", "MARCH    .")]
#[case("to_char('2026-03-05', 'FMMonth FMday')", "March thursday")]
#[case("to_char('2026-03-05', 'IYYY-\"W\"IW-ID')", "2026-W10-4")]
#[case("to_char('2026-03-05', 'DDD')", "064")]
#[case("to_char('2026-03-05 00:00', 'FMHH24')", "0")]
#[case("to_char('2026-03-05', 'YYYY-MM-DDTHH24')", "NULL")]
#[case("to_char('2026-03-05', 'FM')", "NULL")]
#[case("to_char('2026-03-05', '日YYYY')", "日2026")]
#[case("to_char('nope', 'YYYY')", "NULL")]
#[case("to_char(NULL, 'YYYY')", "NULL")]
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
#[case("generate_series(start => 1, stop => 2)", "only positional arguments")]
#[case("other.generate_series(1, 2)", "generate_series")]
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

#[test]
fn url_encode_is_null_when_the_result_could_exceed_the_text_limit() {
    let is_null = |len: usize| run(&format!("SELECT url_encode(repeat('a', {len})) IS NULL"));

    assert_eq!(is_null(3_333_333).unwrap(), ["false"]);
    assert_eq!(is_null(3_333_334).unwrap(), ["true"]);
}

#[rstest::rstest]
#[case("SELECT * FROM generate_series(1, 1000000)")]
#[case("SELECT median(x) OVER (ORDER BY x) FROM (VALUES (1), (2)) t(x)")]
fn long_loops_stop_at_the_deadline(#[case] sql: &str) {
    let store = DocumentStore::new();
    let limits = QueryLimits {
        deadline: Some(std::time::Instant::now()),
        ..QueryLimits::default()
    };
    let result = SqlEngine::new(&store)
        .unwrap()
        .with_limits(limits)
        .execute(sql);

    assert!(result.is_err(), "{sql}");
}

#[rstest::rstest]
#[case("SELECT ARRAY[1, 2]", "[1,2]")]
#[case("SELECT ARRAY[]", "[]")]
#[case("SELECT ARRAY['a', NULL, 1 + 1]", "[\"a\",null,2]")]
#[case("SELECT array_position(ARRAY['a', 'b'], 'b')", "2")]
#[case(
    "SELECT array_to_string(ARRAY[k, k], '-') FROM (VALUES (7)) t(k)",
    "7-7"
)]
#[case(
    "SELECT count(*) FROM (VALUES (1)) t(k) WHERE array_contains(ARRAY[k], 1)",
    "1"
)]
#[case("SELECT sum(v) FROM UNNEST(ARRAY[1, 2, 3]) AS u(v)", "6")]
#[case("SELECT ARRAY[(SELECT max(k) FROM (VALUES (3)) t(k))]", "[3]")]
fn an_array_literal_is_a_json_array(#[case] sql: &str, #[case] expected: &str) {
    assert_eq!(run(sql).unwrap(), [expected], "{sql}");
}

#[test]
fn a_nested_array_literal_is_rejected_rather_than_nested_as_text() {
    let error = run("SELECT ARRAY[ARRAY[1]]").unwrap_err();

    assert!(error.to_string().contains("nested ARRAY"), "{error}");
}

#[test]
fn a_view_keeps_an_array_literal() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("CREATE VIEW v AS SELECT ARRAY[1] AS a")
        .unwrap();

    assert_eq!(
        engine.execute("SELECT a FROM v").unwrap().text_rows(),
        [["[1]"]]
    );
}

#[rstest::rstest]
#[case("SELECT value FROM generate_series(1, (SELECT 3))", &[1, 2, 3])]
#[case("SELECT value FROM generate_series((SELECT 2), abs((SELECT -3)))", &[2, 3])]
#[case(
    "SELECT g.value FROM (VALUES (1), (2)) t(n), \
     generate_series(1, (SELECT t.n)) g",
    &[1, 1, 2]
)]
#[case(
    "SELECT g.value FROM (VALUES (1), (2)) t(n), generate_series(t.n, (SELECT 2)) g",
    &[1, 2, 2]
)]
#[case("SELECT unnest FROM UNNEST(json_array((SELECT 7)))", &[7])]
fn table_function_arguments_may_be_subqueries(#[case] sql: &str, #[case] expected: &[i64]) {
    let store = DocumentStore::new();
    let out = SqlEngine::new(&store).unwrap().execute(sql).unwrap();
    let got: Vec<i64> = out.rows.concat().iter().filter_map(Value::as_i64).collect();

    assert_eq!(got, expected, "{sql}");
}
