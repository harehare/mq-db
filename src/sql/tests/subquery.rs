use super::*;

#[test]
fn test_sql_in_subquery() {
    let store = make_multi_doc_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "SELECT id FROM documents \
             WHERE id IN (SELECT document_id FROM blocks WHERE lang = 'rust') \
             ORDER BY id",
        )
        .unwrap();
    // Docs A (0) and C (2) have a rust block; B (1) doesn't.
    assert_eq!(
        out.text_rows(),
        vec![vec!["0".to_string()], vec!["2".to_string()]]
    );

    let out_not = engine
        .execute(
            "SELECT id FROM documents \
             WHERE id NOT IN (SELECT document_id FROM blocks WHERE lang = 'rust') \
             ORDER BY id",
        )
        .unwrap();
    assert_eq!(out_not.text_rows(), vec![vec!["1".to_string()]]);
}

#[test]
fn test_sql_correlated_exists_and_not_exists() {
    let store = make_multi_doc_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "SELECT d.id FROM documents d \
             WHERE EXISTS (SELECT 1 FROM blocks b WHERE b.document_id = d.id AND b.lang = 'rust') \
             ORDER BY d.id",
        )
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![vec!["0".to_string()], vec!["2".to_string()]]
    );

    let out_not = engine
        .execute(
            "SELECT d.id FROM documents d \
             WHERE NOT EXISTS (SELECT 1 FROM blocks b WHERE b.document_id = d.id AND b.lang = 'rust') \
             ORDER BY d.id",
        )
        .unwrap();
    assert_eq!(out_not.text_rows(), vec![vec!["1".to_string()]]);
}

#[test]
fn test_ddl_create_as_select_if_not_exists_keeps_existing() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE TABLE t AS SELECT 1 AS x").unwrap();
    let out = engine
        .execute("CREATE TABLE IF NOT EXISTS t AS SELECT 2 AS x")
        .unwrap();
    assert_eq!(out.text_rows()[0][0], "already exists");
    let sel = engine.execute("SELECT x FROM t").unwrap();
    assert_eq!(sel.text_rows(), vec![vec!["1".to_string()]]);
}

// DROP TABLE IF EXISTS (must not error on missing table)
#[test]
fn test_ddl_drop_if_exists() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("DROP TABLE IF EXISTS no_such_table")
        .unwrap();
}

#[test]
fn create_view_rejects_duplicate_without_if_not_exists() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE VIEW v AS SELECT 1").unwrap();
    let err = engine.execute("CREATE VIEW v AS SELECT 2").unwrap_err();
    assert!(err.to_string().contains("already exists"));
}

#[test]
fn create_view_if_not_exists_is_a_noop() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE VIEW v AS SELECT 1").unwrap();
    let out = engine
        .execute("CREATE VIEW IF NOT EXISTS v AS SELECT 2")
        .unwrap();
    assert_eq!(out.text_rows()[0][0], "already exists");

    let sel = engine.execute("SELECT * FROM v").unwrap();
    assert_eq!(sel.text_rows(), vec![vec!["1".to_string()]]);
}

#[test]
fn drop_view_if_exists_on_missing_is_noop() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine.execute("DROP VIEW IF EXISTS missing").unwrap();
    assert!(out.text_rows()[0][0].contains("0 view"));
}

#[rstest::rstest]
#[case("l.url LIKE d.title || '%'", 1)]
#[case("l.url NOT LIKE d.title || 'z%'", 1)]
#[case("l.url NOT LIKE d.title", 1)]
#[case("l.url LIKE '%' || d.title", 0)]
#[case("l.url REGEXP d.title", 1)]
#[case("CASE WHEN d.title = 'a' THEN l.url = 'a.md' ELSE false END", 1)]
#[case("l.url = CAST(d.title AS TEXT) || '.md'", 1)]
fn test_sql_correlated_subquery_expression_forms(#[case] cond: &str, #[case] expected: usize) {
    let mut store = DocumentStore::new();
    store.add_str("# a\n\n[x](a.md)\n").unwrap();
    store.add_str("# b\n\nplain\n").unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(&format!(
            "SELECT d.title FROM documents d \
             WHERE EXISTS (SELECT 1 FROM links l WHERE l.document_id = d.id AND {cond})"
        ))
        .unwrap();
    assert_eq!(out.text_rows().len(), expected, "{cond}");
}

#[test]
fn test_sql_delete_with_subquery_and_alias() {
    let mut store = people_engine_store();
    store.add_str("# ann\n\nx\n").unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "DELETE FROM p AS q WHERE q.name IN (SELECT content FROM blocks WHERE block_type = 'heading')",
        )
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["1".to_string()]]);
    assert_eq!(names(&store), vec!["bob", "cy"]);
}

#[test]
fn uncorrelated_scalar_subquery_in_where_matches_per_row_result() {
    let store = make_multi_doc_store();
    let engine = SqlEngine::new(&store).unwrap();
    let uncorrelated = engine
        .execute(
            "SELECT id FROM documents \
             WHERE id > (SELECT min(document_id) FROM blocks) ORDER BY id",
        )
        .unwrap();
    assert_eq!(
        uncorrelated.text_rows(),
        vec![vec!["1".to_string()], vec!["2".to_string()]]
    );
    // Correlated: still evaluated per row.
    let correlated = engine
        .execute(
            "SELECT d.id FROM documents d \
             WHERE d.id = (SELECT max(b.document_id) FROM blocks b WHERE b.document_id = d.id) \
             ORDER BY d.id",
        )
        .unwrap();
    assert_eq!(correlated.text_rows().len(), 3);
}

#[test]
fn uncorrelated_exists_in_where_is_resolved_once() {
    let store = make_multi_doc_store();
    let engine = SqlEngine::new(&store).unwrap();
    let all = engine
        .execute("SELECT count(*) FROM documents WHERE EXISTS (SELECT 1 FROM blocks)")
        .unwrap();
    let none = engine
        .execute("SELECT count(*) FROM documents WHERE EXISTS (SELECT 1 FROM blocks WHERE 1 = 0)")
        .unwrap();
    assert_eq!(all.text_rows()[0][0], "3");
    assert_eq!(none.text_rows()[0][0], "0");
}

#[test]
fn uncorrelated_in_subquery_matches_strings_numbers_and_negation() {
    let store = make_multi_doc_store();
    let engine = SqlEngine::new(&store).unwrap();
    let by_string = engine
        .execute(
            "SELECT count(*) FROM blocks \
             WHERE block_type IN (SELECT block_type FROM blocks WHERE lang = 'rust')",
        )
        .unwrap();
    let direct = engine
        .execute("SELECT count(*) FROM blocks WHERE block_type = 'code'")
        .unwrap();
    assert_eq!(by_string.text_rows(), direct.text_rows());

    let negated = engine
        .execute(
            "SELECT count(*) FROM blocks \
             WHERE block_type NOT IN (SELECT block_type FROM blocks WHERE lang = 'rust')",
        )
        .unwrap();
    let total = engine.execute("SELECT count(*) FROM blocks").unwrap();
    let sum: i64 = direct.text_rows()[0][0].parse::<i64>().unwrap()
        + negated.text_rows()[0][0].parse::<i64>().unwrap();
    assert_eq!(sum.to_string(), total.text_rows()[0][0]);

    // Empty subquery result: IN is never true, NOT IN always is.
    let none_in = engine
        .execute("SELECT count(*) FROM blocks WHERE id IN (SELECT id FROM blocks WHERE 1 = 0)")
        .unwrap();
    assert_eq!(none_in.text_rows()[0][0], "0");
    let none_not_in = engine
        .execute("SELECT count(*) FROM blocks WHERE id NOT IN (SELECT id FROM blocks WHERE 1 = 0)")
        .unwrap();
    assert_eq!(none_not_in.text_rows()[0][0], total.text_rows()[0][0]);
}

#[test]
fn in_subquery_keeps_numeric_looking_text() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE TABLE t (v TEXT)").unwrap();
    engine
        .execute("INSERT INTO t VALUES ('01'), ('NULL'), ('x')")
        .unwrap();
    let out = engine
        .execute("SELECT v FROM t WHERE v IN (SELECT v FROM t) ORDER BY v")
        .unwrap();
    assert_eq!(out.text_rows().len(), 3, "{:?}", out.text_rows());
    assert_eq!(out.text_rows()[0][0], "01");
}

#[test]
fn test_sql_in_subquery_with_large_list_matches_small_list_semantics() {
    let mut store = DocumentStore::new();

    for i in 0..40 {
        store.add_str(&format!("# H{i}\n\ntext\n")).unwrap();
    }

    let engine = SqlEngine::new(&store).unwrap();
    // >= 32 subquery rows takes the hash-set path.
    let big = engine
        .execute("SELECT count(*) FROM documents WHERE id IN (SELECT document_id FROM blocks)")
        .unwrap();
    assert_eq!(big.text_rows()[0][0], "40");
    let none = engine
        .execute("SELECT count(*) FROM documents WHERE id NOT IN (SELECT document_id FROM blocks)")
        .unwrap();
    assert_eq!(none.text_rows()[0][0], "0");
    let and = engine
        .execute(
            "SELECT count(*) FROM documents WHERE id IN (SELECT document_id FROM blocks) AND id > 30",
        )
        .unwrap();
    let expected = engine
        .execute("SELECT count(*) FROM documents WHERE id > 30")
        .unwrap();
    assert_eq!(and.text_rows()[0][0], expected.text_rows()[0][0]);
}

#[test]
fn scalar_subquery_checks_its_shape() {
    let mut store = DocumentStore::new();
    store.add_str("# A\n\n# B\n").unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    assert!(engine.execute("SELECT (SELECT id FROM documents)").is_ok());
    assert!(
        engine
            .execute("SELECT (SELECT block_type FROM blocks) AS x")
            .is_err()
    );
    assert!(
        engine
            .execute("SELECT (SELECT id, path FROM documents) AS x")
            .is_err()
    );
    let out = engine
        .execute("SELECT (SELECT id FROM documents WHERE 1 = 0) AS x")
        .unwrap();
    assert_eq!(out.rows, vec![vec![Value::Null]]);
}

#[test]
fn scalar_subquery_over_empty_table_uses_declared_columns() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE TABLE pending (name TEXT)").unwrap();
    engine
        .execute("CREATE TABLE pair (a TEXT, b TEXT)")
        .unwrap();
    let out = engine
        .execute("SELECT (SELECT * FROM pending) AS v")
        .unwrap();
    assert_eq!(out.rows, vec![vec![Value::Null]]);
    let err = engine
        .execute("SELECT (SELECT * FROM pair)")
        .unwrap_err()
        .to_string();
    assert!(err.contains("one column, got 2"), "{err}");
}

#[test]
fn correlated_exists_on_empty_table_reports_unknown_inner_table() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("CREATE TABLE accounts (account_id INT)")
        .unwrap();
    let err = engine
        .execute(
            "SELECT a.account_id FROM accounts a WHERE EXISTS \
             (SELECT 1 FROM orders o WHERE o.customer_id = a.account_id)",
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("unknown table: orders"), "{err}");
}

#[test]
fn correlated_exists_on_empty_tables_returns_no_rows() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("CREATE TABLE accounts (account_id INT)")
        .unwrap();
    engine
        .execute("CREATE TABLE orders (customer_id INT)")
        .unwrap();
    let out = engine
        .execute(
            "SELECT a.account_id FROM accounts a WHERE EXISTS \
             (SELECT 1 FROM orders o WHERE o.customer_id = a.account_id)",
        )
        .unwrap();
    assert!(out.text_rows().is_empty());
}

#[rstest::rstest]
#[case("SELECT CAST((SELECT 2) AS TEXT)", "2")]
#[case("SELECT CASE WHEN EXISTS (SELECT 1) THEN 'y' ELSE 'n' END", "y")]
#[case("SELECT CASE (SELECT 1) WHEN 1 THEN (SELECT 'one') END", "one")]
#[case("SELECT (SELECT 'abc') LIKE 'a%'", "true")]
fn subquery_nested_in_an_expression_is_evaluated(#[case] sql: &str, #[case] expected: &str) {
    let store = DocumentStore::new();
    let out = SqlEngine::new(&store).unwrap().execute(sql).unwrap();
    assert_eq!(out.text_rows(), vec![vec![expected.to_string()]]);
}

#[test]
fn subquery_in_an_unhandled_position_is_an_error() {
    let store = DocumentStore::new();
    let err = SqlEngine::new(&store)
        .unwrap()
        .execute("SELECT coalesce(trim((SELECT 'a')), 'x')")
        .unwrap_err()
        .to_string();
    assert!(err.contains("unsupported: subquery inside"), "{err}");
}
