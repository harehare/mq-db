//! Every scalar function over awkward arguments: none may panic.

use crate::DocumentStore;
use crate::sql::SqlEngine;
use crate::sql::scalar::scalar_function;
use crate::sql::value::Value;
use std::panic::{AssertUnwindSafe, catch_unwind};

/// The names in the arms of `scalar_function`, so a new one is covered too.
fn names() -> Vec<&'static str> {
    let source = include_str!("../scalar.rs");

    source
        .lines()
        .filter_map(|line| line.trim_start().split_once("=>"))
        .filter(|(patterns, _)| patterns.starts_with('"'))
        .flat_map(|(patterns, _)| patterns.split('"').skip(1).step_by(2))
        .collect()
}

fn awkward_values() -> Vec<Value> {
    let text = [
        "",
        " ",
        "a",
        "日本語",
        "é́🎉",
        "%",
        "%999999999999d",
        "(",
        "$.a[0]",
        "$[999999999999]",
        "{\"a\":[1,{}]}",
        "[1,2]",
        "[1e999]",
        "2026-02-31",
        "-999999999999-01-01",
        "999999999999999999-12-31 99:99:99",
        "2026-01-01T99999999999999999:00:00",
        "month",
        "second",
    ];
    let mut values: Vec<Value> = text.into_iter().map(Value::str).collect();
    values.extend([
        Value::Null,
        Value::Bool(true),
        Value::Int(0),
        Value::Int(1),
        Value::Int(-1),
        Value::Int(i64::MAX),
        Value::Int(i64::MIN),
        Value::Float(-0.5),
        Value::Float(1e308),
        Value::Float(f64::NAN),
        Value::Float(f64::INFINITY),
    ]);

    values
}

/// Calls every function with every list of `values` of each arity in `arities`.
fn panicking_calls(values: &[Value], arities: std::ops::RangeInclusive<usize>) -> Vec<String> {
    let mut calls: Vec<Vec<Value>> = vec![vec![]];
    let mut failures = Vec::new();

    for arity in 0..=*arities.end() {
        if arities.contains(&arity) {
            for name in names() {
                let function = scalar_function(name).expect(name);

                for args in &calls {
                    if catch_unwind(AssertUnwindSafe(|| function(args))).is_err() {
                        let shown: Vec<String> = args.iter().map(|v| format!("{v:?}")).collect();
                        failures.push(format!("{name}({})", shown.join(", ")));
                        break;
                    }
                }
            }
        }

        if arity < *arities.end() {
            calls = calls
                .iter()
                .flat_map(|args| {
                    values.iter().map(|v| {
                        let mut next = args.clone();
                        next.push(v.clone());
                        next
                    })
                })
                .collect();
        }
    }

    failures
}

#[test]
fn no_scalar_function_panics() {
    let failures = panicking_calls(&awkward_values(), 0..=3);

    assert!(failures.is_empty(), "panicked:\n{}", failures.join("\n"));
}

/// Fewer values, so that the functions taking more arguments stay quick to try.
#[test]
fn no_scalar_function_panics_with_many_arguments() {
    let values = [
        Value::str(""),
        Value::str("日本語 a"),
        Value::str("$.a[0]"),
        Value::str("{\"a\":[1]}"),
        Value::Null,
        Value::Int(-1),
        Value::Int(i64::MAX),
        Value::Int(i64::MIN),
    ];
    let failures = panicking_calls(&values, 4..=5);

    assert!(failures.is_empty(), "panicked:\n{}", failures.join("\n"));
}

#[rstest::rstest]
#[case("abs(-9223372036854775807 - 1)", "NULL")]
#[case("mod(-9223372036854775807 - 1, -1)", "0")]
#[case("date('999999999999999999-12-31')", "NULL")]
#[case("date_add('2026-01-01', 9223372036854775807)", "NULL")]
#[case("date_sub('2026-01-01', -9223372036854775807 - 1)", "NULL")]
#[case("date_add('2026-01-01', 100000000, 'second')", "2029-03-03 09:46:40")]
#[case("date_add('2026-01-01', 25, 'hour')", "2026-01-02 01:00:00")]
#[case("date_add('2026-01-01 23:59:00', 2, 'minute')", "2026-01-02 00:01:00")]
#[case("date_sub('2026-01-01', 1, 'second')", "2025-12-31 23:59:59")]
#[case("9223372036854775807 + 1 > 9e18", "true")]
#[case("(-9223372036854775807 - 1) / -1 > 9e18", "true")]
#[case("length(repeat('ab', 9223372036854775807))", "NULL")]
#[case("length(lpad('a', 9223372036854775807))", "NULL")]
#[case("length(rpad('a', 10000001))", "NULL")]
#[case("length(repeat('a', 10000000))", "10000000")]
#[case("replace(repeat('a', 100000), 'a', repeat('b', 1000))", "NULL")]
#[case("regexp_replace(repeat('a', 100000), 'a', repeat('b', 1000))", "NULL")]
#[case(
    "regexp_replace(repeat('a', 100000), '(a+)', repeat('$1', 1000))",
    "NULL"
)]
#[case("concat(repeat('a', 6000000), repeat('b', 6000000))", "NULL")]
#[case("concat_ws(repeat(',', 6000000), 'a', 'b', 'c')", "NULL")]
#[case("repeat('a', 6000000) || repeat('b', 6000000)", "NULL")]
#[case("format('%s%s', repeat('a', 6000000), repeat('b', 6000000))", "NULL")]
#[case("highlight(repeat('a ', 1000), 'a', repeat('*', 100000))", "NULL")]
#[case("json_array(repeat('a', 6000000), repeat('b', 6000000))", "NULL")]
#[case(
    "json_object('a', repeat('a', 6000000), 'b', repeat('b', 6000000))",
    "NULL"
)]
#[case("length(repeat('a', 5000000) || repeat('b', 5000000))", "10000000")]
#[case("replace('a.b.c', '.', '')", "abc")]
#[case("replace('ab', '', '-')", "-a-b-")]
#[case("regexp_replace('a1b22', '([0-9]+)', '<$1>')", "a<1>b<22>")]
fn out_of_range_arguments(#[case] expr: &str, #[case] expected: &str) {
    assert_eq!(run(&format!("SELECT {expr}")), expected, "{expr}");
}

#[rstest::rstest]
#[case("SELECT (-9223372036854775807 - 1) / -1")]
#[case("SELECT (-9223372036854775807 - 1) % -1")]
#[case("SELECT -(-9223372036854775807 - 1)")]
#[case("SELECT 9223372036854775807 + 1, 9223372036854775807 * 2")]
#[case("SELECT 1 / 0, 1 % 0")]
#[case("SELECT CAST(1e308 * 10 AS INTEGER), CAST('999999999999999999999' AS INTEGER)")]
#[case(
    "SELECT sum(x), avg(x), var_pop(x) FROM (VALUES (9223372036854775807), (9223372036854775807)) AS t(x)"
)]
#[case("SELECT '999999-12-31' + INTERVAL '1000000 years'")]
#[case("SELECT '2026-01-01' + INTERVAL '-9223372036854775808 days'")]
#[case("SELECT x FROM (VALUES (1), (2)) AS t(x) LIMIT 9223372036854775807 OFFSET 1")]
#[case(
    "SELECT nth_value(x, 9223372036854775807) OVER (ROWS BETWEEN 1 FOLLOWING AND 2 FOLLOWING) FROM (VALUES (1), (2)) AS t(x)"
)]
#[case(
    "SELECT ntile(9223372036854775807) OVER (), lag(x, 9223372036854775807) OVER () FROM (VALUES (1)) AS t(x)"
)]
#[case(
    "SELECT sum(x) OVER (ROWS BETWEEN 9223372036854775807 PRECEDING AND 9223372036854775807 FOLLOWING) FROM (VALUES (1)) AS t(x)"
)]
#[case(
    "SELECT lag(x, -9223372036854775807) OVER (), lag(x, -9223372036854775807 - 1) OVER () FROM (VALUES (1), (2)) AS t(x)"
)]
#[case("SELECT lead(x, 9223372036854775807) OVER () FROM (VALUES (1), (2)) AS t(x)")]
fn extreme_expressions_do_not_panic(#[case] sql: &str) {
    let store = DocumentStore::new();

    // A result or an error are both fine.
    let _ = SqlEngine::new(&store).unwrap().execute(sql);
}

#[rstest::rstest]
#[case("-1 PRECEDING")]
#[case("-1 FOLLOWING")]
fn a_negative_frame_offset_is_an_error(#[case] bound: &str) {
    let store = DocumentStore::new();
    let sql = format!(
        "SELECT sum(x) OVER (ROWS BETWEEN {bound} AND UNBOUNDED FOLLOWING) FROM (VALUES (1)) AS t(x)"
    );
    let e = SqlEngine::new(&store).unwrap().execute(&sql).unwrap_err();
    assert!(e.to_string().contains("must not be negative"), "{e}");
}

/// Quadratic work in one value took hours, and no timeout could stop it.
#[rstest::rstest]
#[case(
    "SELECT length(translate(repeat('x', 5000000), repeat('a', 5000000) || 'x', repeat('b', 5000000) || 'y'))",
    "5000000"
)]
#[case(
    "SELECT length(trim(BOTH repeat('a', 5000000) || 'x' FROM repeat('x', 5000000)))",
    "0"
)]
#[case(
    "SELECT length(ltrim(repeat('x', 5000000), repeat('a', 5000000) || 'x'))",
    "0"
)]
fn long_character_lists_take_linear_time(#[case] sql: &str, #[case] expected: &str) {
    assert_eq!(run(sql), expected);
}

#[rstest::rstest]
#[case("SELECT translate('hello', 'lol', 'xy')", "hexxy")]
#[case("SELECT translate('abc', 'abc', 'x')", "x")]
#[case("SELECT rtrim('日本語語', '語')", "日本")]
fn character_lists_keep_their_meaning(#[case] sql: &str, #[case] expected: &str) {
    assert_eq!(run(sql), expected);
}

#[test]
fn a_deadline_stops_a_slow_like() {
    let store = DocumentStore::new();
    let started = std::time::Instant::now();
    let deadline = started + std::time::Duration::from_millis(100);
    let sql = "SELECT count(*) FROM (VALUES (1)) AS t(x) \
               WHERE repeat('a', 400000) LIKE '%' || repeat('a', 200000) || '_b%'";
    let e = SqlEngine::new(&store)
        .unwrap()
        .with_limits(crate::QueryLimits {
            deadline: Some(deadline),
            ..Default::default()
        })
        .execute(sql)
        .unwrap_err();
    assert!(e.is_timeout(), "{e}");
}

fn run(sql: &str) -> String {
    let store = DocumentStore::new();

    SqlEngine::new(&store)
        .unwrap()
        .execute(sql)
        .unwrap()
        .text_rows()[0][0]
        .clone()
}
