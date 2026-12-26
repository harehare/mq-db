use super::*;

fn run(sql: &str) -> Result<String, String> {
    let store = DocumentStore::new();
    let out = SqlEngine::new(&store).unwrap().execute(sql);

    out.map(|o| o.text_rows().remove(0).join(" | "))
        .map_err(|e| e.to_string())
}

#[rstest]
#[case("'abc' ~ '^a.c$'", "true")]
#[case("'ABC' ~ 'abc'", "false")]
#[case("'ABC' ~* 'abc'", "true")]
#[case("'abc' !~ 'x'", "true")]
#[case("'ABC' !~* 'abc'", "false")]
#[case("NULL ~ 'a'", "NULL")]
#[case("'a' ~* NULL", "NULL")]
#[case("'abc' SIMILAR TO 'a(b|x)_'", "true")]
#[case("'abc' SIMILAR TO 'b'", "false")]
#[case("'abc' SIMILAR TO '%b%'", "true")]
#[case("'abc' NOT SIMILAR TO 'a%'", "false")]
#[case("'ABC' SIMILAR TO 'abc'", "false")]
#[case("'a.c' SIMILAR TO 'a.c'", "true")]
#[case("'abc' SIMILAR TO 'a.c'", "false")]
#[case("'a%' SIMILAR TO 'a\\%'", "true")]
#[case("'ab' SIMILAR TO 'a!%' ESCAPE '!'", "false")]
#[case("'b7' SIMILAR TO '[a-c][0-9]+'", "true")]
#[case("NULL SIMILAR TO 'a'", "NULL")]
#[case("overlay('hello' PLACING 'XX' FROM 2 FOR 3)", "hXXo")]
#[case("overlay('hello' PLACING 'XX' FROM 2)", "hXXlo")]
#[case("overlay('日本語' PLACING 'x' FROM 2 FOR 1)", "日x語")]
#[case("overlay('abc' PLACING 'x' FROM 9)", "abcx")]
#[case("overlay('abc' PLACING NULL FROM 1)", "NULL")]
#[case("regexp_replace('aBab', 'b', '-', 'gi')", "a-a-")]
#[case("regexp_replace('aa', 'a', 'b', 'g')", "bb")]
#[case("regexp_replace('aa', 'a', 'b', 'x')", "NULL")]
fn text_operators(#[case] expr: &str, #[case] expected: &str) {
    assert_eq!(run(&format!("SELECT {expr}")).unwrap(), expected, "{expr}");
}

#[rstest]
#[case("6 & 3, 6 | 3, ~5, 1 << 3, 16 >> 2")]
#[case("1 << 63, 1 << 64, -8 >> 1, -8 >> 99, 8 << -2, 8 >> -2")]
#[case("NULL & 1, 1 | NULL, ~NULL, NULL << 1")]
#[case(
    "iif(6 & 3 = 2, 1, 0), 1 + 2 & 3, 2 * 3 | 1, (1 << 2) + 1, 1 << 2 + 1, 1 + 2 << 1, (1 | 2) & 3"
)]
#[case("iif(5 & 1 AND 4 & 1, 1, 0), iif(1 << 2 = 4, 1, 0), iif(1 << 2 > 3, 1, 0)")]
fn bit_operators_agree_with_sqlite(#[case] exprs: &str) {
    assert_same_as_sqlite(&format!("SELECT {exprs}"));
}

#[rstest]
#[case("SELECT 1 | 2 & 3", "parentheses")]
#[case("SELECT 7 & 1 << 1", "parentheses")]
#[case("SELECT upper('a', 'b')", "2 argument(s) to upper()")]
#[case("SELECT round()", "0 argument(s) to round()")]
#[case("SELECT replace('a', 'b')", "2 argument(s) to replace()")]
#[case("SELECT nope SIMILAR TO 'a' FROM (VALUES (1)) t(x)", "unknown column")]
#[case(
    "SELECT overlay(nope PLACING 'a' FROM 1) FROM (VALUES (1)) t(x)",
    "unknown column"
)]
fn mistakes_are_errors(#[case] sql: &str, #[case] expected: &str) {
    let error = run(sql).unwrap_err();
    assert!(error.contains(expected), "{sql}: {error}");
}

#[rstest]
#[case("2 = ANY(ARRAY[1, 2])", "true")]
#[case("3 = ANY(ARRAY[1, 2])", "false")]
#[case("3 = ANY(ARRAY[1, NULL])", "NULL")]
#[case("3 <> ALL(ARRAY[1, 2])", "true")]
#[case("3 <> ALL(ARRAY[1, NULL])", "NULL")]
#[case("2 = ANY(SELECT k FROM (VALUES (1), (2)) t(k))", "true")]
#[case("2 <> ALL(SELECT k FROM (VALUES (1), (2)) t(k))", "false")]
#[case("'a' = ANY('[\"a\",\"b\"]')", "true")]
#[case("1 = ANY(ARRAY[])", "false")]
#[case("NULL = ANY(ARRAY[])", "false")]
#[case("1 <> ALL(ARRAY[])", "true")]
#[case("(1, 2) = ANY(ARRAY[])", "false")]
#[case("(1, NULL) = ANY(ARRAY[])", "false")]
#[case("((1, 2)) <> ALL(ARRAY[])", "true")]
#[case("2 = ANY((ARRAY[1, 2]))", "true")]
#[case("2 = ANY(json_array(1, NULL))", "false")]
#[case("2 = ANY(JSON_ARRAY(1, NULL))", "false")]
#[case("(1, 'a') = (1, 'a')", "true")]
#[case("(1, 'a') <> (1, 'b')", "true")]
#[case("(1, NULL) = (1, 2)", "NULL")]
#[case("(1, NULL) = (2, 2)", "false")]
#[case("(1, 2) IN ((3, 4), (1, 2))", "true")]
#[case("(1, 2) NOT IN ((3, 4), (1, 2))", "false")]
#[case("(1, 2) IN ((1, 3), (2, 2), (1, 2), (5, 5), (6, 6))", "true")]
fn any_all_and_row_comparisons(#[case] condition: &str, #[case] expected: &str) {
    let store = DocumentStore::new();
    let out = SqlEngine::new(&store)
        .unwrap()
        .execute(&format!("SELECT {condition}"))
        .unwrap_or_else(|e| panic!("{condition}: {e}"));

    assert_eq!(out.text_rows(), [[expected]], "{condition}");
}

#[rstest]
#[case("SELECT (1, 2) = (1, 2, 3)", "different numbers")]
#[case("SELECT (1, 2) IN (1, 2)", "not a row")]
#[case("SELECT 1 <> ALL('[1]')", "<> ALL")]
#[case("SELECT 1 > ANY(ARRAY[1])", "unsupported")]
#[case("SELECT 1 = ANY(ARRAY[ARRAY[1]])", "nested ARRAY")]
#[case("SELECT ARRAY[ARRAY[1]]", "nested ARRAY")]
#[case("SELECT nope = ANY(ARRAY[]) FROM (VALUES (1)) t(x)", "unknown column")]
#[case(
    "SELECT (x, nope) <> ALL(ARRAY[]) FROM (VALUES (1)) t(x)",
    "unknown column"
)]
fn forms_without_a_rewrite_are_errors(#[case] sql: &str, #[case] message: &str) {
    let store = DocumentStore::new();
    let error = SqlEngine::new(&store).unwrap().execute(sql).unwrap_err();

    assert!(error.to_string().contains(message), "{sql}: {error}");
}

#[rstest]
#[case("1 = ANY(ARRAY[])", "false")]
#[case("1 <> ALL(ARRAY[])", "true")]
#[case("(1, 2) = ANY(ARRAY[])", "false")]
#[case("(1, 2) <> ALL(ARRAY[])", "true")]
fn empty_array_comparisons_survive_a_view(#[case] condition: &str, #[case] expected: &str) {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute(&format!("CREATE VIEW v AS SELECT {condition} AS found"))
        .unwrap();
    let out = engine.execute("SELECT found FROM v").unwrap();

    assert_eq!(out.text_rows(), [[expected]], "{condition}");
}
