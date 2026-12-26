use super::*;

fn one(expr: &str) -> String {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let sql = format!("SELECT {expr}");

    engine
        .execute(&sql)
        .unwrap()
        .text_rows()
        .remove(0)
        .remove(0)
}

#[rstest]
// `||` with NULL is NULL; concat() skips it.
#[case("'a' || NULL", "NULL")]
#[case("NULL || 'a'", "NULL")]
#[case("concat('a', NULL, 'b')", "ab")]
// Rounding never saturates or loses digits.
#[case("round(1e30) = 1e30", "true")]
#[case("trunc(1e30) = 1e30", "true")]
#[case("ceil(1e30) = 1e30", "true")]
#[case("floor(-1e30) = -1e30", "true")]
#[case("round(9007199254740993)", "9007199254740993")]
#[case("floor(9007199254740993)", "9007199254740993")]
#[case("round(1.5, 400)", "1.5")]
#[case("round(1.5, -400)", "0")]
#[case("round(12345, -2)", "12300")]
#[case("round(-2.5)", "-3")]
#[case("typeof(round(2.5))", "integer")]
#[case("ceiling(1.2)", "2")]
#[case("-9223372036854775808", "-9223372036854775808")]
// Booleans and mixed numbers compare exactly.
#[case("TRUE > FALSE", "true")]
#[case("FALSE >= TRUE", "false")]
#[case("9007199254740993 <= 9007199254740992.0", "false")]
#[case("9007199254740992.0 < 9007199254740993", "true")]
#[case("1 < 1.5", "true")]
#[case("-0 = '-0'", "false")]
#[case("0 = '0'", "true")]
#[case("7 = '07'", "false")]
#[case("substring('hello', 2, 9223372036854775807)", "ello")]
#[case("substring('hello', -9223372036854775807, 3)", "")]
#[case("substring('hello', 0, 3)", "he")]
#[case("substring('日本語', 2, 1)", "本")]
#[case("substring('abc', 9)", "")]
#[case("position('本' IN '日本')", "2")]
#[case("left('日本語', 2)", "日本")]
#[case("left('abc', 9)", "abc")]
#[case("left('abc', -1)", "")]
#[case("right('日本語', 2)", "本語")]
#[case("right('abc', 0)", "")]
#[case("right('abc', 9)", "abc")]
fn values(#[case] expr: &str, #[case] expected: &str) {
    assert_eq!(one(expr), expected, "{expr}");
}

#[rstest]
#[case("typeof(CAST('3' AS INT4))", "integer")]
#[case("typeof(CAST('3' AS INT8))", "integer")]
#[case("typeof(CAST('1.5' AS DECIMAL))", "float")]
#[case("CAST('1.567' AS DECIMAL(10, 2))", "1.57")]
#[case("CAST('1.5' AS NUMERIC(10))", "2")]
#[case("CAST('abc' AS NUMERIC)", "NULL")]
#[case("typeof(CAST('2' AS FLOAT8))", "float")]
#[case("CAST('2024-01-02T03:04:05' AS DATE)", "2024-01-02")]
#[case("CAST('2024-01-02T03:04:05Z' AS TIMESTAMP)", "2024-01-02 03:04:05")]
#[case("CAST('abc' AS DATE)", "NULL")]
fn casts(#[case] expr: &str, #[case] expected: &str) {
    assert_eq!(one(expr), expected, "{expr}");
}

#[rstest]
#[case("'50%' LIKE '50!%' ESCAPE '!'", "true")]
#[case("'ABC' LIKE '%b%'", "true")]
#[case("'ABC' ILIKE 'a_c'", "true")]
#[case("'abc' NOT LIKE 'b%'", "true")]
#[case("NULL LIKE '%'", "NULL")]
#[case("'a' LIKE NULL", "NULL")]
#[case("12 LIKE '1%'", "true")]
#[case("'日本語' LIKE '_本%'", "true")]
// Took time exponential in the number of `%`.
#[case("repeat('a', 5000) LIKE '%a%a%a%a%a%a%a%a%a%a%b'", "false")]
fn like(#[case] expr: &str, #[case] expected: &str) {
    assert_eq!(one(expr), expected, "{expr}");
}

#[rstest]
#[case("date_trunc('week', '2024-03-15')", "2024-03-11")]
#[case("date_trunc('week', '2024-03-17')", "2024-03-11")]
#[case("date_trunc('quarter', '2024-05-15')", "2024-04-01")]
#[case("date_trunc('second', '2024-05-15 01:02:03')", "2024-05-15 01:02:03")]
#[case("EXTRACT(QUARTER FROM '2024-12-01')", "4")]
#[case("EXTRACT(WEEK FROM '2024-03-15')", "11")]
// The ISO year differs from the calendar year around New Year.
#[case("date_part('week', '2021-01-03')", "53")]
#[case("date_part('isoyear', '2021-01-03')", "2020")]
#[case("date_part('week', '2024-12-30')", "1")]
#[case("date_part('isodow', '2024-03-17')", "7")]
#[case("date_part('year', '2024-03-15')", "2024")]
#[case("date_part('nope', '2024-03-15')", "NULL")]
#[case("date_diff('week', '2024-03-15', '2024-03-18')", "1")]
#[case("date_diff('hour', '2024-01-01 23:59:00', '2024-01-02 01:00:00')", "2")]
#[case("date_diff('minute', '2024-01-01', '2024-01-01 00:05:59')", "5")]
#[case("date_diff('quarter', '2023-12-31', '2024-04-01')", "2")]
#[case("date_add('2024-01-31', 1, 'quarter')", "2024-04-30")]
#[case("date_add('2024-01-31', 2, 'week')", "2024-02-14")]
#[case("date_add('2024-01-31', 1, 'fortnight')", "NULL")]
#[case("date_add('2024-01-31', 1, NULL)", "2024-02-01")]
#[case("date_sub('2024-01-31', 1, 'WEEK')", "2024-01-24")]
#[case("date_trunc('fortnight', '2024-01-31')", "NULL")]
#[case("date_diff('days', '2024-01-01', '2024-01-31')", "NULL")]
#[case("datetime('2024-01-02')", "2024-01-02 00:00:00")]
#[case("datetime('x')", "NULL")]
#[case("from_unixtime(86399)", "1970-01-01 23:59:59")]
#[case("from_unixtime(-1)", "1969-12-31 23:59:59")]
#[case("from_unixtime(9223372036854775807)", "NULL")]
#[case(
    "strftime('%e %b %B %y %I%p %F %T %u %V', '2024-03-05 13:04:05')",
    " 5 Mar March 24 01PM 2024-03-05 13:04:05 2 10"
)]
fn dates(#[case] expr: &str, #[case] expected: &str) {
    assert_eq!(one(expr), expected, "{expr}");
}

#[rstest]
#[case("contains('hello', 'ell')", "true")]
#[case("contains('hello', 'x')", "false")]
#[case("contains(NULL, 'x')", "NULL")]
#[case("levenshtein('kitten', 'sitting')", "3")]
#[case("levenshtein('', '日本')", "2")]
#[case("levenshtein('a', NULL)", "NULL")]
#[case("levenshtein(repeat('a', 10001), 'a')", "NULL")]
#[case(
    "sha256('abc')",
    "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
)]
#[case("regexp_split_to_array('a1b22c', '[0-9]+')", r#"["a","b","c"]"#)]
#[case("regexp_split_to_array('a', '(')", "NULL")]
#[case("array_to_string('[\"a\",null,2]', '-')", "a-2")]
#[case("array_to_string('{}', '-')", "NULL")]
#[case("array_contains('[\"rust\",\"db\"]', 'db')", "true")]
#[case("array_contains('[1,2]', 3)", "false")]
#[case("array_contains('[1,2]', NULL)", "NULL")]
#[case("array_contains('nope', 1)", "NULL")]
#[case(
    "json_remove('{\"a\":{\"b\":1,\"c\":2}}', '$.a.b')",
    r#"{"a":{"c":2}}"#
)]
#[case("json_remove('[1,2,3]', '$[0]', '$[9]')", "[2,3]")]
#[case("json_remove('{}', '$')", "NULL")]
fn new_functions(#[case] expr: &str, #[case] expected: &str) {
    assert_eq!(one(expr), expected, "{expr}");
}

#[rstest]
#[case("count_if(x > 2)", "2")]
#[case("count_if(x IS NULL)", "1")]
#[case("percentile_disc(0.5) WITHIN GROUP (ORDER BY x)", "2")]
#[case("percentile_disc(0) WITHIN GROUP (ORDER BY x)", "1")]
#[case("percentile_disc(1) WITHIN GROUP (ORDER BY x)", "4")]
#[case("percentile_disc(0.5) WITHIN GROUP (ORDER BY x DESC)", "3")]
#[case("percentile_cont(0.25) WITHIN GROUP (ORDER BY x DESC)", "3.25")]
fn new_aggregates(#[case] expr: &str, #[case] expected: &str) {
    let from = "FROM (VALUES (4), (1), (NULL), (3), (2)) AS t(x)";
    assert_eq!(one(&format!("{expr} {from}")), expected, "{expr}");
}

#[rstest]
#[case("max(1, 2)")]
#[case("sum(1, 2)")]
#[case("count_if(TRUE, FALSE)")]
#[case("percentile_disc(2) WITHIN GROUP (ORDER BY 1)")]
fn bad_aggregates_are_errors(#[case] expr: &str) {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();

    assert!(engine.execute(&format!("SELECT {expr}")).is_err(), "{expr}");
}

#[rstest]
#[case("('b'), (5), ('a')")]
#[case("('a'), (5), ('b')")]
#[case("(5), ('b'), ('a')")]
#[case("('10'), ('9')")]
#[case("('9'), ('10')")]
#[case("(true), (2), (NULL)")]
fn min_and_max_are_the_ends_of_the_order_by(#[case] values: &str) {
    let store = DocumentStore::new();
    let run = |select: &str| {
        SqlEngine::new(&store)
            .unwrap()
            .execute(&format!("WITH t(x) AS (VALUES {values}) {select}"))
            .unwrap()
            .rows
    };
    let sorted = run("SELECT x FROM t WHERE x IS NOT NULL ORDER BY x").concat();
    let (first, last) = (sorted[0].clone(), sorted[sorted.len() - 1].clone());
    let expected = vec![vec![first.clone(), last.clone(), first, last]];

    assert_eq!(
        run("SELECT min(x), max(x), min_by(x, x), max_by(x, x) FROM t"),
        expected
    );
    assert_eq!(
        run(
            "SELECT DISTINCT min(x) OVER (), max(x) OVER (), min_by(x, x) OVER (), max_by(x, x) OVER () FROM t"
        ),
        expected
    );
}

#[rstest]
#[case("year('2026-03-15 10:20:30')", "2026")]
#[case("quarter('2026-03-15')", "1")]
#[case("month('2026-03-15')", "3")]
#[case("day('2026-03-15')", "15")]
#[case("hour('2026-03-15 10:20:30')", "10")]
#[case("minute('2026-03-15 10:20:30')", "20")]
#[case("second('2026-03-15 10:20:30')", "30")]
#[case("year('soon')", "NULL")]
#[case("dayname('2026-03-15')", "Sunday")]
#[case("monthname('2026-03-15')", "March")]
#[case("dayname(NULL)", "NULL")]
#[case("datediff('day', '2026-01-01', '2026-01-31')", "30")]
#[case("nvl(NULL, 2)", "2")]
#[case("if(1 = 1, 'a', 'b')", "a")]
#[case("unicode('A')", "65")]
#[case("btrim('  a  ')", "a")]
#[case("btrim('xxaxx', 'x')", "a")]
fn common_spellings_from_other_databases(#[case] call: &str, #[case] expected: &str) {
    let store = DocumentStore::new();
    let out = SqlEngine::new(&store)
        .unwrap()
        .execute(&format!("SELECT {call}"))
        .unwrap();

    assert_eq!(out.text_rows(), [[expected]], "{call}");
}

#[rstest]
#[case("arg_max(k, v)", "a")]
#[case("arg_min(k, v)", "b")]
#[case("listagg(k, '/')", "a/b")]
fn common_aggregate_spellings(#[case] call: &str, #[case] expected: &str) {
    let store = DocumentStore::new();
    let out = SqlEngine::new(&store)
        .unwrap()
        .execute(&format!(
            "SELECT {call} FROM (VALUES ('a', 2), ('b', 1)) t(k, v)"
        ))
        .unwrap();

    assert_eq!(out.text_rows(), [[expected]], "{call}");
}

/// 2^60 is displayed as `1152921504606847000`, which is not the integer it holds.
#[rstest::rstest]
#[case::join("SELECT count(*) FROM f JOIN t ON f.x = t.x")]
#[case::long_in_list(&format!(
    "SELECT count(*) FROM f WHERE x IN ('1152921504606847000'{})",
    ", 'other'".repeat(31)
))]
fn a_large_float_matches_the_text_it_displays_as(#[case] sql: &str) {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();

    for setup in [
        "CREATE TABLE f (x REAL)",
        "INSERT INTO f VALUES (1152921504606846976.0)",
        "CREATE TABLE t (x TEXT)",
        "INSERT INTO t VALUES ('1152921504606847000')",
    ] {
        engine.execute(setup).unwrap();
    }

    assert_eq!(engine.execute(sql).unwrap().text_rows()[0][0], "1");
}
