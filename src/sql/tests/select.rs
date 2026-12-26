use super::*;

#[test]
fn test_sql_select_all_blocks() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT block_type, content FROM blocks ORDER BY pre")
        .unwrap();
    assert!(!out.text_rows().is_empty());
}

#[test]
fn test_sql_heading_filter() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT content FROM blocks WHERE block_type = 'heading' ORDER BY pre")
        .unwrap();
    assert_eq!(out.text_rows().len(), 3);
}

#[test]
fn test_query_output_table() {
    let out = QueryOutput {
        columns: vec!["id".to_string(), "type".to_string()],
        rows: vec![
            vec![Value::Int(1), Value::str("heading")],
            vec![Value::Int(2), Value::str("paragraph")],
        ],
    };
    let table = out.to_table();
    assert!(table.contains("heading"));
    assert!(table.contains("paragraph"));
    assert!(table.contains("2 rows"));
}

#[test]
fn test_sql_count_aggregate() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT count(*) FROM blocks WHERE block_type = 'heading'")
        .unwrap();
    assert_eq!(out.text_rows().len(), 1);
    assert_eq!(out.text_rows()[0][0], "3");
}

#[test]
fn test_sql_count_with_grouped_column() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT block_type, count(*) FROM blocks GROUP BY block_type")
        .unwrap();
    assert!(!out.text_rows().is_empty());
}

#[test]
fn test_sql_count_with_ungrouped_column_errors() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let err = engine
        .execute("SELECT count(*), content FROM blocks")
        .unwrap_err();
    assert!(err.to_string().contains("GROUP BY"));
}

#[test]
fn test_sql_limit() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT content FROM blocks LIMIT 2")
        .unwrap();
    assert_eq!(out.text_rows().len(), 2);
}

#[test]
fn test_sql_offset() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let all = engine
        .execute("SELECT content FROM blocks ORDER BY pre")
        .unwrap();
    let offset = engine
        .execute("SELECT content FROM blocks ORDER BY pre LIMIT 100 OFFSET 2")
        .unwrap();
    assert_eq!(offset.text_rows(), all.text_rows()[2..]);
}

#[test]
fn test_sql_offset_past_end_returns_empty() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT content FROM blocks LIMIT 100 OFFSET 1000")
        .unwrap();
    assert!(out.text_rows().is_empty());
}

#[test]
fn test_sql_having() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "SELECT block_type, count(*) FROM blocks GROUP BY block_type \
             HAVING count(*) > 1 ORDER BY block_type",
        )
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![
            vec!["heading".to_string(), "3".to_string()],
            vec!["paragraph".to_string(), "2".to_string()],
        ]
    );
}

#[test]
fn test_sql_union() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "SELECT content FROM blocks WHERE block_type = 'heading' \
             UNION SELECT content FROM blocks WHERE block_type = 'heading'",
        )
        .unwrap();
    assert_eq!(out.text_rows().len(), 3);

    let out_all = engine
        .execute(
            "SELECT content FROM blocks WHERE block_type = 'heading' \
             UNION ALL SELECT content FROM blocks WHERE block_type = 'heading'",
        )
        .unwrap();
    assert_eq!(out_all.text_rows().len(), 6);
}

#[test]
fn test_sql_intersect_and_except() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let intersect = engine
        .execute(
            "SELECT content FROM blocks WHERE block_type = 'heading' \
             INTERSECT SELECT content FROM blocks WHERE content = 'Architecture'",
        )
        .unwrap();
    assert_eq!(
        intersect.text_rows(),
        vec![vec!["Architecture".to_string()]]
    );

    let except = engine
        .execute(
            "SELECT content FROM blocks WHERE block_type = 'heading' \
             EXCEPT SELECT content FROM blocks WHERE content = 'Architecture'",
        )
        .unwrap();
    assert_eq!(except.text_rows().len(), 2);
    assert!(!except.text_rows().iter().any(|r| r[0] == "Architecture"));
}

#[test]
fn test_sql_group_by_order_by_is_applied() {
    let store = make_multi_doc_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "SELECT document_id, COUNT(*) AS n FROM blocks \
             GROUP BY document_id ORDER BY document_id DESC",
        )
        .unwrap();
    let ids: Vec<i64> = out
        .text_rows()
        .iter()
        .map(|r| r[0].parse().unwrap())
        .collect();
    assert_eq!(ids, vec![2, 1, 0]);
}

// `n` names the `COUNT(*) AS n` alias (not an input column), so it must still
// resolve rather than sorting as if every group were equal.
#[test]
fn test_sql_group_by_order_by_select_alias() {
    let store = make_multi_doc_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "SELECT document_id, COUNT(*) AS n FROM blocks \
             GROUP BY document_id ORDER BY n DESC, document_id",
        )
        .unwrap();
    let ns: Vec<i64> = out
        .text_rows()
        .iter()
        .map(|r| r[1].parse().unwrap())
        .collect();
    let mut sorted = ns.clone();
    sorted.sort_by(|a, b| b.cmp(a));
    assert_eq!(ns, sorted);
}

#[test]
fn test_sql_unknown_column_errors() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();

    let err = engine
        .execute("SELECT path, no_such_column FROM documents")
        .unwrap_err();
    assert!(err.to_string().contains("unknown column: no_such_column"));

    let err = engine
        .execute("SELECT path FROM documents WHERE no_such_column = 'x'")
        .unwrap_err();
    assert!(err.to_string().contains("unknown column: no_such_column"));

    let err = engine
        .execute("SELECT path FROM documents ORDER BY no_such_column")
        .unwrap_err();
    assert!(err.to_string().contains("unknown column: no_such_column"));

    // Real columns, aliases, and ordinal ORDER BY must be unaffected.
    engine
        .execute("SELECT path FROM documents WHERE title IS NOT NULL")
        .unwrap();
    engine
        .execute("SELECT path FROM documents ORDER BY 1")
        .unwrap();
}

#[test]
fn test_sql_order_by_desc() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT content FROM blocks ORDER BY pre DESC LIMIT 1")
        .unwrap();
    assert_eq!(out.text_rows().len(), 1);
}

#[test]
fn test_sql_engine_zero_copy() {
    let mut store = DocumentStore::new();

    for _ in 0..100 {
        store.add_str("# Heading\n\nParagraph text\n").unwrap();
    }

    let start = std::time::Instant::now();
    let _engine = SqlEngine::new(&store).unwrap();
    let elapsed = start.elapsed();
    // Bound loosened from 1ms to 5ms when `TermIndex` (a fourth
    // per-document index) was added; still catches anything
    // pathological (e.g. accidental file I/O or O(n^2) behaviour) while
    // tolerating cold-start allocator/thread warmup noise on the first
    // test invocation in a fresh process.
    assert!(
        elapsed.as_micros() < 5000,
        "SqlEngine::new took {}us — should be cheap",
        elapsed.as_micros()
    );
}

// make_store() produces:
//   "# Doc\n\n## Architecture\n\nDetails\n\n```rust\nfn main(){}\n```\n\n## Other\n\nOther\n"
// → heading×3, paragraph×2, code×1  (6 blocks total)

#[rstest]
#[case("SELECT content FROM blocks WHERE block_type = 'heading'", 3)]
#[case("SELECT content FROM blocks WHERE block_type = 'paragraph'", 2)]
#[case("SELECT content FROM blocks WHERE block_type = 'code'", 1)]
#[case("SELECT content FROM blocks WHERE block_type = 'list'", 0)]
fn test_sql_where_block_type_param(#[case] sql: &str, #[case] expected: usize) {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    assert_eq!(engine.execute(sql).unwrap().text_rows().len(), expected);
}

#[rstest]
#[case("SELECT content FROM blocks LIMIT 1", 1)]
#[case("SELECT content FROM blocks LIMIT 3", 3)]
#[case("SELECT content FROM blocks LIMIT 5", 5)]
#[case("SELECT content FROM blocks LIMIT 1000", 6)]
fn test_sql_limit_row_count_param(#[case] sql: &str, #[case] expected: usize) {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    assert_eq!(engine.execute(sql).unwrap().text_rows().len(), expected);
}

#[rstest]
#[case("SELECT count(*) FROM blocks", "6")]
#[case("SELECT count(*) FROM blocks WHERE block_type = 'heading'", "3")]
#[case("SELECT count(*) FROM blocks WHERE block_type = 'code'", "1")]
fn test_sql_count_aggregate_param(#[case] sql: &str, #[case] expected: &str) {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine.execute(sql).unwrap();
    assert_eq!(out.text_rows().len(), 1);
    assert_eq!(out.text_rows()[0][0], expected);
}

// depth = 0 should return all non-heading blocks (paragraphs + code), not 0 rows
#[test]
fn test_sql_depth_zero_returns_non_headings() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT content FROM blocks WHERE depth = 0")
        .unwrap();
    // make_store has 2 paragraphs + 1 code block = 3 non-heading blocks
    assert_eq!(
        out.text_rows().len(),
        3,
        "depth=0 must return non-heading blocks"
    );
}

// lang = '' should return non-code blocks (paragraph, heading blocks have empty lang)
#[test]
fn test_sql_empty_lang_returns_non_code_blocks() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT block_type FROM blocks WHERE lang = ''")
        .unwrap();
    // make_store: 3 headings + 2 paragraphs = 5 blocks with no lang
    assert_eq!(
        out.text_rows().len(),
        5,
        "lang='' must return non-code blocks"
    );
}

// to_table() must not let newlines inside cells break the table row structure
#[test]
fn test_to_table_newline_in_cell() {
    let out = QueryOutput {
        columns: vec!["content".to_string()],
        rows: vec![
            vec![Value::str("line one\nline two")],
            vec![Value::str("plain")],
        ],
    };
    let table = out.to_table();
    // Lines that start with '│' = header + 2 data rows = 3 (no extra split)
    let bar_lines: Vec<&str> = table.lines().filter(|l| l.starts_with('│')).collect();
    assert_eq!(
        bar_lines.len(),
        3,
        "newline in cell must not produce extra table rows"
    );
    // The first data row (index 1, after the header) must contain the normalised content
    assert!(bar_lines[1].contains("line one line two"));
}

#[test]
fn test_sql_group_concat() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT group_concat(content) FROM blocks WHERE block_type = 'heading'")
        .unwrap();
    assert_eq!(out.text_rows()[0][0], "Doc,Architecture,Other");
}

#[test]
fn test_sql_string_agg_custom_separator() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT string_agg(content, ' | ') FROM blocks WHERE block_type = 'heading'")
        .unwrap();
    assert_eq!(out.text_rows()[0][0], "Doc | Architecture | Other");
}

#[test]
fn test_sql_count_distinct() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT count(DISTINCT block_type) FROM blocks")
        .unwrap();
    assert_eq!(out.text_rows()[0][0], "3");
}

#[test]
fn test_sql_order_by_mixed_null_and_numbers_is_total() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("CREATE TABLE v (name TEXT, embedding TEXT)")
        .unwrap();
    let values: Vec<String> = (0..200)
        .map(|i| {
            if i % 3 == 0 {
                format!("('n{i}', 'bad')")
            } else {
                format!("('n{i}', '[1,{i}]')")
            }
        })
        .collect();
    engine
        .execute(&format!("INSERT INTO v VALUES {}", values.join(",")))
        .unwrap();
    let out = engine
        .execute("SELECT name, cosine_similarity(embedding, '[1,0]') AS s FROM v ORDER BY s DESC")
        .unwrap();
    assert_eq!(out.text_rows().len(), 200);
    let nulls = out.text_rows().iter().filter(|r| r[1] == "NULL").count();
    assert_eq!(nulls, 67);
    // Every number must come before every NULL.
    let first_null = out.text_rows().iter().position(|r| r[1] == "NULL").unwrap();
    assert!(out.text_rows()[first_null..].iter().all(|r| r[1] == "NULL"));
    // And the numbers must be in descending order.
    let nums: Vec<f64> = out.text_rows()[..first_null]
        .iter()
        .map(|r| r[1].parse().unwrap())
        .collect();
    assert!(nums.windows(2).all(|w| w[0] >= w[1]));
}

#[test]
fn test_sql_order_by_mixed_integer_and_numeric_string_keys() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE TABLE v (name TEXT)").unwrap();
    engine
        .execute("INSERT INTO v VALUES ('first'), ('second'), ('third')")
        .unwrap();
    let out = engine
        .execute(
            "SELECT name FROM v ORDER BY CASE WHEN name = 'first' THEN 10 ELSE '2' END ASC, name",
        )
        .unwrap();
    let out_text = out.text_rows();
    let names: Vec<&str> = out_text.iter().map(|r| r[0].as_str()).collect();
    assert_eq!(names, vec!["second", "third", "first"]);
}

#[test]
fn empty_wildcard_query_keeps_schema_columns_for_aliases() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let n = engine
        .execute("SELECT * FROM blocks LIMIT 1")
        .unwrap()
        .columns
        .len();
    let names: Vec<String> = (0..n).map(|i| format!("c{i}")).collect();
    let out = engine
        .execute(&format!(
            "WITH t({}) AS (SELECT * FROM blocks WHERE 1 = 0) SELECT c0 FROM t",
            names.join(", ")
        ))
        .unwrap();
    assert!(out.text_rows().is_empty());
    engine
        .execute(&format!(
            "CREATE VIEW v ({}) AS SELECT * FROM blocks WHERE 1 = 0",
            names.join(", ")
        ))
        .unwrap();
}

#[test]
fn derived_table_in_from_with_column_aliases() {
    let mut store = DocumentStore::new();
    store.add_str("# A\n\n## B\n\ntext\n").unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "SELECT h.t, h.d FROM (SELECT content, depth FROM blocks WHERE block_type = 'heading') \
             AS h(t, d) WHERE h.d = 2",
        )
        .unwrap();
    assert_eq!(out.rows, vec![vec![Value::str("B"), Value::Int(2)]]);
}

#[test]
fn ordinals_and_group_by_all() {
    let mut store = DocumentStore::new();
    store
        .add_str("# A\n\none\n\ntwo\n\n## B\n\nthree\n")
        .unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let expected = vec![
        vec![Value::str("paragraph"), Value::Int(3)],
        vec![Value::str("heading"), Value::Int(2)],
    ];
    for sql in [
        "SELECT block_type, count(*) FROM blocks GROUP BY 1 ORDER BY 2 DESC",
        "SELECT block_type, count(*) FROM blocks GROUP BY ALL ORDER BY 2 DESC",
    ] {
        assert_eq!(engine.execute(sql).unwrap().rows, expected, "{sql}");
    }
    let out = engine
        .execute("SELECT content, depth FROM blocks WHERE block_type = 'heading' ORDER BY 2 DESC")
        .unwrap();
    assert_eq!(out.rows[0][0], Value::str("B"));
}

#[test]
fn summarize_reports_per_column_statistics() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(&format!("SUMMARIZE {WINDOW_DATA} SELECT g, x FROM t"))
        .unwrap();
    assert_eq!(out.columns[0], "column_name");
    let g = &out.rows[0];
    assert_eq!(
        &g[..5],
        &[
            Value::str("g"),
            Value::str("text"),
            Value::str("a"),
            Value::str("c"),
            Value::Int(3),
        ]
    );
    assert_eq!(g[6], Value::str("a"), "top value");
    let x = &out.rows[1];
    assert_eq!(x[1], Value::str("integer"));
    assert_eq!((x[2].clone(), x[3].clone()), (Value::Int(1), Value::Int(7)));
    assert_eq!((x[7].clone(), x[8].clone()), (Value::Int(7), Value::Int(1)));
    assert_eq!(x[5], Value::Float(20.0 / 6.0));
}

#[test]
fn a_bare_fence_adds_no_empty_code_language() {
    let mut store = DocumentStore::new();
    store
        .add_str("```\nplain\n```\n\n```rust\nfn f() {}\n```\n")
        .unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT content FROM blocks WHERE block_type = 'code' AND lang = ''")
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["plain"]]);
    let out = engine
        .execute("SELECT code_languages FROM documents")
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec![r#"["rust"]"#]]);
}

#[test]
fn a_paragraph_with_inline_markup_is_one_block_of_readable_text() {
    let mut store = DocumentStore::new();
    store
        .add_str("Rotate keys, see [Error codes](errors.md) and *notes*.\nSecond line with `code`.\n\nNext.\n")
        .unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT content FROM blocks WHERE block_type = 'paragraph' ORDER BY pre")
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![
            vec!["Rotate keys, see Error codes and notes.\nSecond line with code."],
            vec!["Next."]
        ]
    );
}

#[test]
fn uneven_values_rows_are_an_error() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    assert!(engine.execute("SUMMARIZE (VALUES (1, 2), (3))").is_err());
    assert!(
        engine
            .execute("SELECT * FROM (VALUES (1, 2), (3)) v")
            .is_err()
    );
}

#[rstest]
#[case("SELECT 'b' AS x UNION ALL SELECT 'a' ORDER BY x", &["a", "b"])]
#[case("SELECT 'a' AS x UNION SELECT 'b' ORDER BY 1 DESC", &["b", "a"])]
#[case("SELECT 'c' AS x UNION ALL SELECT 'a' UNION ALL SELECT 'b' ORDER BY x LIMIT 2 OFFSET 1", &["b", "c"])]
#[case("VALUES ('b'), ('a') ORDER BY column1", &["a", "b"])]
#[case("SELECT 'k' AS x, 'b' AS x UNION ALL SELECT 'k', 'a' ORDER BY 2", &["k", "k"])]
#[case("SELECT 1 AS x, 20 AS \"X\" UNION ALL SELECT 2, 10 ORDER BY 2", &["2", "1"])]
#[case("SELECT 1 AS \"#1\", 20 AS \"#1\" UNION ALL SELECT 2, 10 ORDER BY 2", &["2", "1"])]
#[case("SELECT NULL AS v UNION ALL SELECT 1 ORDER BY v NULLS LAST LIMIT 1", &["1"])]
#[case("SELECT 1 AS v UNION ALL SELECT NULL ORDER BY v DESC NULLS FIRST LIMIT 1", &["NULL"])]
fn test_sql_set_operation_order_by(#[case] sql: &str, #[case] first: &[&str]) {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine.execute(sql).unwrap();
    let got: Vec<String> = out.rows.iter().map(|r| r[0].display()).collect();
    assert_eq!(got, first);
}

#[rstest]
#[case("SELECT * FROM (VALUES (NULL), (2), (1)) s ORDER BY column1 NULLS LAST", &["1", "2", "NULL"])]
#[case("SELECT * FROM (VALUES (NULL), (2), (1)) s ORDER BY column1 NULLS LAST LIMIT 2", &["1", "2"])]
#[case("SELECT column1 FROM (VALUES (NULL), (2), (1)) s ORDER BY column1 DESC NULLS FIRST LIMIT 2", &["NULL", "2"])]
#[case("SELECT column1 FROM (VALUES (NULL), (2), (1)) s GROUP BY column1 ORDER BY column1 NULLS LAST", &["1", "2", "NULL"])]
#[case("WITH RECURSIVE r(n) AS (SELECT 1 FROM (VALUES (1), (2)) s UNION SELECT n + 1 FROM r WHERE n < 3 LIMIT 2) SELECT * FROM r", &["1", "2"])]
#[case("WITH RECURSIVE r(n) AS (SELECT 1 AS seed UNION ALL SELECT n + 1 FROM r WHERE n < 3 ORDER BY seed DESC) SELECT n FROM r", &["3", "2", "1"])]
#[case("WITH RECURSIVE r(n) AS (SELECT 1 AS seed UNION ALL SELECT n + 1 FROM r WHERE n < 3 ORDER BY abs(n) DESC) SELECT n FROM r", &["3", "2", "1"])]
// Anchor-only and CTE-only names in one key.
#[case("WITH RECURSIVE r(n, bias) AS (SELECT 1 AS seed, 10 AS base UNION ALL SELECT n + 1, bias FROM r WHERE n < 3 ORDER BY seed + bias DESC LIMIT 1) SELECT n FROM r", &["3"])]
// `b` is position 2 in the anchor and 1 in the CTE: the anchor wins even beside `c`.
#[case("WITH RECURSIVE r(b, c) AS (SELECT 1 AS a, 10 AS b UNION ALL SELECT b + 1, c - 1 FROM r WHERE b < 3 ORDER BY b + c) SELECT b FROM r", &["3", "2", "1"])]
fn test_sql_order_by_nulls_and_recursive_binding(#[case] sql: &str, #[case] want: &[&str]) {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine.execute(sql).unwrap();
    let got: Vec<String> = out.rows.iter().map(|r| r[0].display()).collect();
    assert_eq!(got, want);
}

#[test]
fn test_sql_set_operation_order_by_unknown_column_errors() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    assert!(
        engine
            .execute("SELECT 'a' AS x UNION SELECT 'b' ORDER BY nope")
            .is_err()
    );
}

#[test]
fn numeric_looking_cells_of_a_table_act_as_numbers() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    for sql in [
        "CREATE TABLE n (id INTEGER, v INTEGER)",
        "INSERT INTO n VALUES (1, 10), (2, 20), (3, 30)",
    ] {
        engine.execute(sql).unwrap();
    }
    let one = |sql: &str| engine.execute(sql).unwrap().text_rows()[0].join("|");
    assert_eq!(
        one("SELECT sum(v), avg(v), min(v), max(v), count(v) FROM n"),
        "60|20|10|30|3"
    );
    assert_eq!(one("SELECT -v FROM n WHERE id = 1"), "-10");
    assert_eq!(
        one("SELECT CASE v WHEN 10 THEN 'ten' ELSE 'other' END FROM n WHERE id = 1"),
        "ten"
    );
    assert_eq!(one("SELECT nullif(v, 10) FROM n WHERE id = 1"), "NULL");
    assert_eq!(one("SELECT nullif(v, 11) FROM n WHERE id = 1"), "10");
    assert_eq!(
        one("SELECT sum(v) OVER () FROM n ORDER BY id LIMIT 1"),
        "60"
    );
    assert_eq!(one("SELECT sum(v) FROM n WHERE id > 3"), "NULL");
}

#[rstest::rstest]
#[case::named(
    "SELECT depth, lang FROM blocks WHERE block_type IN ('heading', 'code') ORDER BY pre"
)]
#[case::quoted(
    "SELECT \"blocks.depth\" AS depth, \"blocks.lang\" AS lang FROM blocks \
     WHERE block_type IN ('heading', 'code') ORDER BY pre"
)]
#[case::wildcard("SELECT * FROM blocks WHERE block_type IN ('heading', 'code') ORDER BY pre")]
#[case::view("SELECT * FROM v ORDER BY pre")]
fn test_sql_depth_and_lang_are_filled_when_read(#[case] sql: &str) {
    let mut store = DocumentStore::new();
    store.add_str("## A\n\n```rust\nfn a() {}\n```\n").unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("CREATE VIEW v AS SELECT depth, lang, pre FROM blocks")
        .unwrap();
    let out = engine.execute(sql).unwrap();
    let column = |name: &str| out.columns.iter().position(|c| c == name).unwrap();
    assert_eq!(out.rows[0][column("depth")], Value::Int(2));
    assert_eq!(out.rows[1][column("lang")], Value::str("rust"));
}

#[rstest::rstest]
#[case("SELECT count(*) FROM blocks", &[6])]
#[case("SELECT count(*), count(*) + 1 FROM blocks", &[6, 7])]
#[case("SELECT count(*) FROM blocks HAVING count(*) > 100", &[])]
#[case("SELECT count(*) FROM blocks LIMIT 1 OFFSET 1", &[])]
#[case("SELECT count(*), count(lang), count(DISTINCT document_id) FROM blocks", &[6, 6, 2])]
#[case("SELECT count(*) FILTER (WHERE block_type = 'code') FROM blocks", &[1])]
fn test_sql_count_star_without_where(#[case] sql: &str, #[case] expected: &[i64]) {
    let mut store = DocumentStore::new();
    store
        .add_str("# A\n\none\n\n```rust\nfn a() {}\n```\n")
        .unwrap();
    store.add_str("# B\n\ntwo\n\nthree\n").unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine.execute(sql).unwrap();
    let got: Vec<i64> = out.rows.concat().iter().filter_map(Value::as_i64).collect();
    assert_eq!(got, expected);
}

#[rstest::rstest]
#[case("SELECT * EXCLUDE (b) FROM t", &["a", "c"])]
#[case("SELECT * EXCLUDE b FROM t", &["a", "c"])]
#[case("SELECT * EXCLUDE (A, c) FROM t", &["b"])]
#[case("SELECT t.* EXCLUDE (a), a FROM t", &["b", "c", "a"])]
#[case("SELECT * EXCLUDE (b) FROM t WHERE b > 0 ORDER BY b", &["a", "c"])]
#[case("SELECT * EXCLUDE (b) FROM t WHERE false", &["a", "c"])]
fn exclude_drops_columns_from_a_wildcard(#[case] sql: &str, #[case] columns: &[&str]) {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("CREATE TABLE t (a INTEGER, b INTEGER, c INTEGER)")
        .unwrap();
    engine.execute("INSERT INTO t VALUES (1, 2, 3)").unwrap();
    let out = engine.execute(sql).unwrap();

    assert_eq!(out.columns, columns, "{sql}");
    assert!(
        out.rows.iter().all(|row| row.len() == columns.len()),
        "{sql}"
    );
}

#[rstest::rstest]
#[case("SELECT * EXCLUDE (t.id) FROM t CROSS JOIN u", &["n", "id"])]
#[case("SELECT * EXCLUDE (U.ID) FROM t CROSS JOIN u", &["id", "n"])]
#[case("SELECT * EXCLUDE (id) FROM t CROSS JOIN u", &["n"])]
#[case("SELECT t.* EXCLUDE (t.id), u.* FROM t CROSS JOIN u", &["n", "id"])]
fn a_qualified_exclusion_drops_one_side(#[case] sql: &str, #[case] columns: &[&str]) {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("CREATE TABLE t (id INTEGER, n TEXT)")
        .unwrap();
    engine.execute("CREATE TABLE u (id INTEGER)").unwrap();
    engine.execute("INSERT INTO t VALUES (1, 'a')").unwrap();
    engine.execute("INSERT INTO u VALUES (2)").unwrap();

    assert_eq!(engine.execute(sql).unwrap().columns, columns, "{sql}");
}

#[rstest::rstest]
#[case(r#"SELECT * EXCLUDE ("a.id") FROM t AS a"#, &["1", "3"])]
#[case("SELECT * EXCLUDE (a.id) FROM t AS a", &["2", "3"])]
#[case("SELECT * EXCLUDE (id) FROM t AS a", &["2", "3"])]
#[case(r#"SELECT * EXCLUDE (a."a.id") FROM t AS a"#, &["1", "3"])]
fn a_quoted_name_with_a_dot_is_not_a_qualified_one(#[case] sql: &str, #[case] row: &[&str]) {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute(r#"CREATE TABLE t (id INTEGER, "a.id" INTEGER, label INTEGER)"#)
        .unwrap();
    engine.execute("INSERT INTO t VALUES (1, 2, 3)").unwrap();

    assert_eq!(engine.execute(sql).unwrap().text_rows(), [row], "{sql}");
}

#[rstest::rstest]
#[case(r#"SELECT * EXCLUDE (id) FROM "x.y""#, &["2", "3"])]
#[case(r#"SELECT * EXCLUDE (id) FROM "x.y" ORDER BY n"#, &["2", "3"])]
#[case(r#"SELECT * EXCLUDE ("y.id") FROM "x.y""#, &["1", "3"])]
#[case(r#"SELECT * EXCLUDE ("X.Y".id) FROM "x.y""#, &["2", "3"])]
#[case(r#"SELECT * EXCLUDE (id) FROM "x.y" AS "P.q""#, &["2", "3"])]
#[case(r#"SELECT "x.y".* EXCLUDE (id) FROM "x.y" CROSS JOIN u"#, &["2", "3"])]
#[case(r#"SELECT * EXCLUDE (id, k) FROM "x.y" JOIN u ON u.k = n"#, &["2", "3"])]
#[case(r#"UPDATE "x.y" SET n = 3 RETURNING * EXCLUDE (id)"#, &["2", "3"])]
fn exclude_reads_a_table_name_with_a_dot(#[case] sql: &str, #[case] row: &[&str]) {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute(r#"CREATE TABLE "x.y" (id INTEGER, "y.id" INTEGER, n INTEGER)"#)
        .unwrap();
    engine
        .execute(r#"INSERT INTO "x.y" VALUES (1, 2, 3)"#)
        .unwrap();
    engine.execute("CREATE TABLE u (k INTEGER)").unwrap();
    engine.execute("INSERT INTO u VALUES (3)").unwrap();

    assert_eq!(engine.execute(sql).unwrap().text_rows(), [row], "{sql}");
}

#[rstest::rstest]
#[case("SELECT t.* EXCLUDE (u.id) FROM t CROSS JOIN u")]
#[case("SELECT * EXCLUDE (nope.id) FROM t")]
fn excluding_a_column_the_wildcard_lacks_is_an_error(#[case] sql: &str) {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE TABLE t (id INTEGER)").unwrap();
    engine.execute("CREATE TABLE u (id INTEGER)").unwrap();
    engine.execute("INSERT INTO t VALUES (1)").unwrap();
    engine.execute("INSERT INTO u VALUES (2)").unwrap();
    let error = engine.execute(sql).unwrap_err().to_string();

    assert!(error.contains("unknown column"), "{sql}: {error}");
}

#[rstest::rstest]
#[case("SELECT * EXCLUDE (note) FROM t WHERE false")]
#[case("SELECT * EXCLUDE (t.note) FROM t")]
#[case("SELECT a.* EXCLUDE (note) FROM t AS a")]
fn a_copy_of_a_wildcard_keeps_column_types(#[case] query: &str) {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("CREATE TABLE t (id INTEGER, note TEXT)")
        .unwrap();
    engine.execute("INSERT INTO t VALUES (NULL, 'a')").unwrap();
    engine
        .execute(&format!("CREATE TABLE u AS {query}"))
        .unwrap();

    assert_eq!(
        engine.execute("DESC u").unwrap().text_rows(),
        [["id", "integer"]],
        "{query}"
    );
}

#[rstest::rstest]
#[case("block_type")]
#[case("(block_type)")]
fn group_by_reads_a_parenthesised_name(#[case] key: &str) {
    let mut store = DocumentStore::new();
    store.add_str("# a\n").unwrap();
    let engine = SqlEngine::new(&store).unwrap();

    // An alias of another name, then one an input column shadows.
    for sql in [
        format!(
            "SELECT upper(block_type) AS kind, count(*) FROM blocks GROUP BY {}",
            key.replace("block_type", "kind")
        ),
        format!("SELECT block_type, count(*) FROM blocks GROUP BY {key}"),
    ] {
        let out = engine
            .execute(&sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        assert_eq!(out.rows.len(), 1, "{sql}");
    }
}

#[test]
fn exclude_works_on_blocks_and_in_a_new_table() {
    let mut store = DocumentStore::new();
    store.add_str("# a\n").unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let all = engine
        .execute("SELECT * FROM blocks")
        .unwrap()
        .columns
        .len();
    engine
        .execute("CREATE TABLE u AS SELECT * EXCLUDE (content, properties) FROM blocks")
        .unwrap();

    assert_eq!(
        engine.execute("SELECT * FROM u").unwrap().columns.len(),
        all - 2
    );
}

#[test]
fn exclude_of_an_unknown_column_is_an_error() {
    let mut store = DocumentStore::new();
    store.add_str("# a\n").unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let error = engine
        .execute("SELECT * EXCLUDE (nope) FROM blocks")
        .unwrap_err();

    assert!(error.to_string().contains("nope"), "{error}");
}

#[test]
fn test_to_table_aligns_wide_characters() {
    let out = QueryOutput {
        columns: vec!["content".to_string()],
        rows: vec![
            vec![Value::str("日本語の見出し")],
            vec![Value::str("あ".repeat(80))],
            vec![Value::str("plain")],
        ],
    };
    let table = out.to_table();
    let widths: std::collections::HashSet<usize> = table
        .lines()
        .filter(|l| !l.starts_with('('))
        .map(unicode_width::UnicodeWidthStr::width)
        .collect();
    assert_eq!(widths.len(), 1, "every line has the same display width");
}
