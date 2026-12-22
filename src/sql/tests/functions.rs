use super::*;

#[test]
fn test_sql_under_function() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "SELECT b.content FROM blocks b
         WHERE under(b.pre, b.post,
           (SELECT pre FROM blocks WHERE block_type='heading' AND content='Architecture'),
           (SELECT post FROM blocks WHERE block_type='heading' AND content='Architecture')
         )",
        )
        .unwrap();
    assert_eq!(out.text_rows().len(), 2);
}

#[test]
fn test_sql_date_functions() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "SELECT date_trunc('month', '2024-03-15'), \
             date_diff('day', '2024-01-01', '2024-03-15'), \
             date_diff('month', '2024-01-01', '2024-03-15'), \
             date_add('2024-01-31', 1, 'month'), \
             date_sub('2024-03-15', 10, 'day'), \
             strftime('%Y/%m/%d', '2024-03-15')",
        )
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![vec![
            "2024-03-01".to_string(),
            "74".to_string(),
            "2".to_string(),
            "2024-02-29".to_string(),
            "2024-03-05".to_string(),
            "2024/03/15".to_string(),
        ]]
    );
}

#[test]
fn test_sql_extract() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT EXTRACT(YEAR FROM '2024-03-15T10:30:00'), EXTRACT(HOUR FROM '2024-03-15T10:30:00')")
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![vec!["2024".to_string(), "10".to_string()]]
    );
}

#[test]
fn test_sql_regexp_operator() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT content FROM blocks WHERE content REGEXP '^Arch.*ure$'")
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["Architecture".to_string()]]);

    let negated = engine
        .execute("SELECT content FROM blocks WHERE content NOT REGEXP '^Arch'")
        .unwrap();
    assert!(!negated.text_rows().iter().any(|r| r[0] == "Architecture"));
}

#[test]
fn test_sql_regexp_functions() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "SELECT regexp_like('hello world', 'wor.d'), \
             regexp_replace('hello world', 'o', '0'), \
             regexp_extract('id-1234', '(\\d+)', 1)",
        )
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![vec![
            "true".to_string(),
            "hell0 w0rld".to_string(),
            "1234".to_string(),
        ]]
    );
}

#[test]
fn test_sql_like() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT content FROM blocks WHERE content LIKE '%chitect%'")
        .unwrap();
    assert!(!out.text_rows().is_empty());
}

#[rstest]
#[case("SELECT content FROM blocks WHERE content LIKE '%Doc%'", 1)]
#[case("SELECT content FROM blocks WHERE content LIKE '%chitect%'", 1)]
#[case("SELECT content FROM blocks WHERE content LIKE '%Other%'", 2)]
#[case("SELECT content FROM blocks WHERE content LIKE '%Details%'", 1)]
#[case("SELECT content FROM blocks WHERE content LIKE '%nonexistent%'", 0)]
fn test_sql_like_pattern_param(#[case] sql: &str, #[case] expected: usize) {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    assert_eq!(engine.execute(sql).unwrap().text_rows().len(), expected);
}

// mq() scalar function applied to a literal markdown string
#[test]
fn test_mq_scalar_function() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT mq('.h1 | to_text', '# Hello\n\nWorld\n') AS title FROM blocks LIMIT 1")
        .unwrap();
    assert_eq!(out.text_rows().len(), 1);
    assert_eq!(out.text_rows()[0][0], "Hello");
}

fn eval_one(sql: &str) -> String {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute(sql).unwrap().text_rows()[0][0].clone()
}

#[rstest]
// string functions
#[case("SELECT lower('Hello')", "hello")]
#[case("SELECT upper('Hello')", "HELLO")]
#[case("SELECT length('héllo')", "5")]
#[case("SELECT trim('  hi  ')", "hi")]
#[case("SELECT ltrim('  hi  ')", "hi  ")]
#[case("SELECT rtrim('  hi  ')", "  hi")]
#[case("SELECT trim(LEADING 'x' FROM 'xxhixx')", "hixx")]
#[case("SELECT trim(TRAILING 'x' FROM 'xxhixx')", "xxhi")]
#[case("SELECT trim('x' FROM 'xxhixx')", "hi")]
#[case("SELECT concat('a', 'b', 'c')", "abc")]
#[case("SELECT concat_ws('-', 'a', 'b', NULL, 'c')", "a-b-c")]
#[case("SELECT replace('foobar', 'o', '0')", "f00bar")]
#[case("SELECT left('hello', 3)", "hel")]
#[case("SELECT right('hello', 3)", "llo")]
#[case("SELECT lpad('7', 3, '0')", "007")]
#[case("SELECT rpad('7', 3, '0')", "700")]
#[case("SELECT reverse('hello')", "olleh")]
#[case("SELECT repeat('ab', 3)", "ababab")]
#[case("SELECT initcap('hello world')", "Hello World")]
#[case("SELECT ascii('A')", "65")]
#[case("SELECT chr(65)", "A")]
#[case("SELECT instr('hello world', 'world')", "7")]
#[case("SELECT position('world' in 'hello world')", "7")]
#[case("SELECT split_part('a,b,c', ',', 2)", "b")]
#[case("SELECT substring('hello world', 1, 5)", "hello")]
#[case("SELECT substring('hello world' from 7)", "world")]
#[case("SELECT substr('hello world', 7, 5)", "world")]
// numeric functions
#[case("SELECT abs(-5)", "5")]
#[case("SELECT abs(-5.5)", "5.5")]
#[case("SELECT round(3.456, 2)", "3.46")]
#[case("SELECT round(3.5)", "4")]
#[case("SELECT ceil(3.1)", "4")]
#[case("SELECT floor(3.9)", "3")]
#[case("SELECT trunc(3.789, 1)", "3.7")]
#[case("SELECT mod(10, 3)", "1")]
#[case("SELECT power(2, 10)", "1024")]
#[case("SELECT sqrt(16)", "4")]
#[case("SELECT sign(-3)", "-1")]
#[case("SELECT greatest(3, 7, 2)", "7")]
#[case("SELECT least(3, 7, 2)", "2")]
// null handling
#[case("SELECT coalesce(NULL, NULL, 'x')", "x")]
#[case("SELECT ifnull(NULL, 'y')", "y")]
#[case("SELECT nullif('a', 'a')", "NULL")]
#[case("SELECT nullif('a', 'b')", "a")]
// misc
#[case("SELECT typeof('x')", "text")]
#[case("SELECT typeof(1)", "integer")]
// CASE
#[case(
    "SELECT CASE WHEN 1 = 2 THEN 'a' WHEN 1 = 1 THEN 'b' ELSE 'c' END",
    "b"
)]
#[case("SELECT CASE 2 WHEN 1 THEN 'a' WHEN 2 THEN 'b' ELSE 'c' END", "b")]
#[case("SELECT CASE WHEN 1 = 2 THEN 'a' ELSE 'c' END", "c")]
fn test_sql_scalar_functions(#[case] sql: &str, #[case] expected: &str) {
    assert_eq!(eval_one(sql), expected);
}

#[test]
fn test_sql_where_constant_float_cast_keeps_fraction() {
    let mut store = DocumentStore::new();
    store.add_str("# A\n\nx\n\ny\n").unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT id FROM documents WHERE block_count / CAST(2 AS FLOAT) > 1.25")
        .unwrap();
    let all = engine.execute("SELECT block_count FROM documents").unwrap();
    let n: f64 = all.text_rows()[0][0].parse().unwrap();
    assert_eq!(out.text_rows().len(), usize::from(n / 2.0 > 1.25));
}

#[rstest::rstest]
#[case("1 = '1'", "true")]
#[case("'1' = 1", "true")]
#[case("1 <> '1'", "false")]
#[case("1 = '01'", "false")]
#[case("1 = ' 1'", "false")]
#[case("1 = 'x'", "false")]
#[case("2 > '1'", "true")]
#[case("1 < '10'", "true")]
fn test_sql_integer_string_comparison(#[case] expr: &str, #[case] expected: &str) {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine.execute(&format!("SELECT {expr}")).unwrap();
    assert_eq!(out.text_rows()[0][0], expected, "{expr}");
}

#[rstest::rstest]
#[case("SELECT '30' + 1", "31")]
#[case("SELECT '1.5' * 2", "3")]
#[case("SELECT 7 / '2'", "3")]
#[case("SELECT 'abc' + 1", "NULL")]
#[case("SELECT '' + 1", "NULL")]
fn test_sql_arithmetic_on_numeric_text(#[case] sql: &str, #[case] expected: &str) {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    assert_eq!(
        engine.execute(sql).unwrap().text_rows()[0][0],
        expected,
        "{sql}"
    );
}

#[rstest]
#[case(
    "SELECT upper(lang) AS l, count(*) FROM blocks WHERE block_type = 'code' GROUP BY 1 ORDER BY 1"
)]
#[case(
    "SELECT upper(lang) AS l, count(*) FROM blocks WHERE block_type = 'code' GROUP BY upper(lang) ORDER BY 1"
)]
#[case(
    "SELECT upper(lang) AS l, count(*) FROM blocks WHERE block_type = 'code' GROUP BY ALL ORDER BY 1"
)]
#[case(
    "SELECT upper(b.lang) AS l, count(*) FROM blocks b JOIN documents d ON d.id = b.document_id WHERE b.block_type = 'code' GROUP BY 1 ORDER BY 1"
)]
fn group_by_a_scalar_function_projects_its_value(#[case] sql: &str) {
    let mut store = DocumentStore::new();
    store
        .add_str("```rust\na\n```\n\n```rust\nb\n```\n\n```bash\nc\n```\n")
        .unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    assert_eq!(
        engine.execute(sql).unwrap().text_rows(),
        vec![vec!["BASH", "1"], vec!["RUST", "2"]]
    );
}

#[rstest::rstest]
#[case("count(*) FILTER (WHERE x > 1)", "3")]
#[case("sum(x) FILTER (WHERE x > 100)", "NULL")]
#[case("sum(DISTINCT x)", "6")]
#[case("avg(DISTINCT x)", "2")]
#[case("count(DISTINCT x)", "3")]
#[case("string_agg(DISTINCT x, '-')", "1-2-3")]
#[case("array_agg(x)", "[1,2,2,3,null]")]
#[case("array_agg(DISTINCT x) FILTER (WHERE x < 3)", "[1,2]")]
#[case("array_agg(x) FILTER (WHERE x > 100)", "NULL")]
#[case("median(x)", "2")]
#[case("var_pop(x)", "0.5")]
#[case("round(stddev(x), 4)", "0.8165")]
#[case("bool_and(x > 0)", "true")]
#[case("every(x > 1)", "false")]
#[case("bool_or(x = 3)", "true")]
fn aggregates(#[case] aggregate: &str, #[case] expected: &str) {
    let store = DocumentStore::new();
    let sql = format!("SELECT {aggregate} FROM (VALUES (1), (2), (2), (3), (NULL)) t(x)");
    let out = SqlEngine::new(&store).unwrap().execute(&sql).unwrap();
    assert_eq!(out.text_rows()[0][0], expected, "{sql}");
}

#[rstest::rstest]
#[case("json_array(1, 'a', NULL, true)", r#"[1,"a",null,true]"#)]
#[case("json_object('a', 1)", r#"{"a":1}"#)]
#[case("json(' [1, 2] ')", "[1,2]")]
#[case("json_valid('{')", "false")]
#[case("json_type('[]')", "array")]
#[case("json_array_length('[1,2,3]')", "3")]
#[case("random() >= 0 AND random() < 1", "true")]
#[case("octet_length('é')", "2")]
#[case("starts_with('abc', 'ab')", "true")]
#[case("ends_with('abc', 'ab')", "false")]
#[case("cbrt(27)", "3")]
#[case("round(degrees(atan2(1, 1)))", "45")]
#[case("round(sin(radians(90)))", "1")]
fn standard_scalar_functions(#[case] expr: &str, #[case] expected: &str) {
    let store = DocumentStore::new();
    let out = SqlEngine::new(&store)
        .unwrap()
        .execute(&format!("SELECT {expr}"))
        .unwrap();
    assert_eq!(out.text_rows()[0][0], expected, "{expr}");
}

#[rstest::rstest]
#[case("count(*) + 1", "4")]
#[case("round(avg(x), 2)", "1.67")]
#[case("coalesce(max(x), 9)", "2")]
#[case("CASE WHEN sum(x) > 4 THEN 'big' ELSE 'small' END", "big")]
#[case("CAST(min(x) AS TEXT)", "1")]
fn aggregate_inside_an_expression_returns_one_row(#[case] expr: &str, #[case] expected: &str) {
    let store = DocumentStore::new();
    let sql = format!("SELECT {expr} FROM (VALUES (1), (2), (2)) t(x)");
    let out = SqlEngine::new(&store).unwrap().execute(&sql).unwrap();
    assert_eq!(out.text_rows(), vec![vec![expected.to_string()]], "{sql}");
}

#[test]
fn mq_reused_engine_keeps_no_state_between_calls() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let run = |program: &str, content: &str| {
        engine
            .execute(&format!("SELECT mq('{program}', '{content}')"))
            .unwrap()
            .text_rows()[0][0]
            .clone()
    };

    for _ in 0..2 {
        assert_eq!(run("let x = to_text() | x", "a"), "a");
        assert_eq!(run("def f(): \"d\"; | f()", "b"), "d");
        assert_eq!(run("x", "c"), "NULL");
        assert_eq!(run("f()", "c"), "NULL");
        assert_eq!(run("to_text(", "c"), "NULL");
        assert_eq!(run("", "c"), "NULL");
    }

    // Past the program cap the engine is replaced.
    for i in 0..100 {
        assert_eq!(
            run(&format!("to_text() | add(\"{i}\")"), "n"),
            format!("n{i}")
        );
    }
}
