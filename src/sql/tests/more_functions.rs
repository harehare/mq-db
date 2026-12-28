use super::*;

fn run(sql: &str) -> Vec<String> {
    let mut store = DocumentStore::new();
    store
        .add_str("---\nauthor: ann\nrev: 2\ntags: [a, b]\n---\n\n# A\n")
        .unwrap();
    store.add_str("# B\n").unwrap();
    SqlEngine::new(&store)
        .unwrap()
        .execute(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .text_rows()
        .iter()
        .map(|r| r.join(" | "))
        .collect()
}

#[rstest::rstest]
#[case("log(2, 8)", "3")]
#[case("log(1000)", "3")]
#[case("strpos('abc', 'c')", "3")]
#[case("iif(1 > 0, 'y', 'n')", "y")]
#[case("iif(NULL, 'y', 'n')", "n")]
#[case(
    "format('%s=%03d|%.2f|%-3s|%%', 'x', -5, 1.5, 'a')",
    "x=-05|1.50|a  |%"
)]
#[case("printf('%5s', 'ab')", "   ab")]
#[case("format('%q', 1)", "NULL")]
#[case("format('%s %s', 1)", "NULL")]
#[case("translate('abcabc', 'abc', 'xy')", "xyxy")]
#[case("date('2026-03-04 10:20:30')", "2026-03-04")]
#[case("date('nope')", "NULL")]
#[case("unixepoch('1970-01-02 00:00:01')", "86401")]
#[case("unixepoch('now') > 1700000000", "true")]
#[case("json_keys('{\"b\":1,\"a\":2}')", "[\"b\",\"a\"]")]
#[case("json_keys('[1]')", "NULL")]
#[case("json_set('{\"a\":1}', '$.a', 2)", "{\"a\":2}")]
#[case("json_set('{}', '$.a.b', 'x')", "{\"a\":{\"b\":\"x\"}}")]
#[case("json_set('[1]', '$[1]', 2, '$[9]', 3)", "[1,2]")]
#[case("json_set('{\"a\":1}', '$.a.b', 2)", "{\"a\":1}")]
#[case("json_set('{}', '$[', 2)", "NULL")]
fn scalar_functions(#[case] expr: &str, #[case] expected: &str) {
    assert_eq!(run(&format!("SELECT {expr}")), [expected], "{expr}");
}

#[rstest::rstest]
#[case(
    "SELECT json_agg(x), json_group_array(x) FROM (SELECT 1 AS x UNION ALL SELECT 2) t",
    "[1,2] | [1,2]"
)]
#[case(
    "SELECT json_object_agg(k, v) FROM \
     (SELECT 'b' AS k, 1 AS v UNION ALL SELECT 'a', 2 UNION ALL SELECT 'b', 3 \
      UNION ALL SELECT NULL, 4) t",
    "{\"b\":3,\"a\":2}"
)]
#[case(
    "SELECT json_group_object(id, path) FROM documents WHERE id > 9",
    "NULL"
)]
fn json_aggregates(#[case] sql: &str, #[case] expected: &str) {
    assert_eq!(run(sql), [expected], "{sql}");
}

#[test]
fn json_each_lists_the_members_of_a_value() {
    assert_eq!(
        run("SELECT * FROM json_each('{\"n\":null,\"o\":{\"x\":1},\"s\":\"v\"}')"),
        [
            "n | NULL | null",
            "o | {\"x\":1} | object",
            "s | v | string"
        ]
    );
    assert_eq!(
        run("SELECT j.k, j.v FROM json_each('[7,8]') AS j(k, v, t) ORDER BY j.k DESC"),
        ["1 | 8", "0 | 7"]
    );
}

#[test]
fn json_each_reads_columns_of_the_tables_before_it() {
    let pairs = "SELECT d.id, e.key FROM documents d";

    assert_eq!(
        run(&format!(
            "{pairs}, json_each(d.properties) e ORDER BY d.id, e.key"
        )),
        ["0 | author", "0 | rev", "0 | tags"]
    );
    assert_eq!(
        run(&format!(
            "{pairs} LEFT JOIN json_each(d.properties) e ON e.key = 'rev' ORDER BY d.id"
        )),
        ["0 | rev", "1 | NULL"]
    );
    assert_eq!(
        run("SELECT d.id FROM documents d WHERE EXISTS \
             (SELECT 1 FROM json_each(d.properties) WHERE value = 'ann')"),
        ["0"]
    );
}

#[rstest::rstest]
#[case("SELECT * FROM json_each('1')", "object or array")]
#[case("SELECT * FROM json_each('x', 'y')", "usage")]
#[case("SELECT json_object_agg(1)", "key and a value")]
#[case(
    "SELECT * FROM documents d RIGHT JOIN json_each(d.tags) e ON true",
    "RIGHT / FULL"
)]
fn bad_calls_are_errors(#[case] sql: &str, #[case] message: &str) {
    let store = DocumentStore::new();
    let error = SqlEngine::new(&store)
        .unwrap()
        .execute(sql)
        .unwrap_err()
        .to_string();

    assert!(error.contains(message), "{sql}: {error}");
}

#[rstest::rstest]
#[case("instr('a', 'abc')", "0")]
#[case("strpos('', 'x')", "0")]
#[case("instr('abc', '')", "0")]
#[case("instr('日本語の本', '本')", "2")]
fn instr_handles_a_needle_longer_than_the_text(#[case] expr: &str, #[case] expected: &str) {
    assert_eq!(run(&format!("SELECT {expr}")), [expected], "{expr}");
}

#[rstest::rstest]
#[case("hex('a€')", "61E282AC")]
#[case("unhex('61e282ac')", "a€")]
#[case("unhex('6')", "NULL")]
#[case("unhex('zz')", "NULL")]
#[case("unhex('ff')", "NULL")]
#[case("julianday('1970-01-01')", "2440587.5")]
#[case("julianday('2000-01-01 12:00:00')", "2451545")]
#[case("julianday('nonsense')", "NULL")]
#[case("julianday('2000-01-01T18:00:00.000Z')", "2451545.25")]
#[case("julianday('2000-01-01T12:00:00+06:00')", "2451544.75")]
#[case("julianday('2000-01-01T12:00:00-0600')", "2451545.25")]
#[case("julianday('2000-01-01T12:00:00+99:00')", "NULL")]
#[case("unixepoch('2000-01-01T12:00:00.5+06:00')", "946728000")]
#[case(
    "json_patch('{\"a\":1,\"b\":{\"c\":2,\"d\":3}}', '{\"a\":null,\"b\":{\"c\":4}}')",
    r#"{"b":{"c":4,"d":3}}"#
)]
#[case("json_patch('[1]', '{\"a\":1}')", r#"{"a":1}"#)]
#[case("json_patch('{', '{}')", "NULL")]
fn functions_known_from_sqlite(#[case] expr: &str, #[case] expected: &str) {
    let store = crate::DocumentStore::new();
    let engine = crate::SqlEngine::new(&store).unwrap();

    let out = engine.execute(&format!("SELECT {expr}")).unwrap();

    assert_eq!(out.rows[0][0].display(), expected);
}

#[rstest::rstest]
#[case("2000-01-01T12:00:00.500Z")]
#[case("2000-01-01 12:00:00.25+01:00")]
#[case("2000-01-01 00:30:00-05:30")]
fn julianday_keeps_fractions_and_offsets(#[case] time: &str) {
    super::assert_same_as_sqlite(&format!(
        "SELECT (julianday('{time}') - julianday('2000-01-01 12:00:00')) * 86400"
    ));
}
