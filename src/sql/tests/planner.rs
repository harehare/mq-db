use super::*;

#[test]
fn cost_based_planner_picks_cheaper_of_two_candidates() {
    let mut store = DocumentStore::new();
    store
        .add_str("# Doc\n\nP1\n\nP2\n\nP3\n\nP4\n\n```rust\nfn main(){}\n```\n")
        .unwrap();
    let engine = SqlEngine::new(&store).unwrap();

    let stmts = Parser::parse_sql(
        &GenericDialect {},
        "SELECT * FROM blocks WHERE block_type = 'paragraph' AND lang = 'rust'",
    )
    .unwrap();
    let Statement::Query(q) = stmts.into_iter().next().unwrap() else {
        panic!("expected query")
    };
    let SetExpr::Select(select) = q.body.as_ref() else {
        panic!("expected select")
    };
    let candidates = candidate_hints_for_where(select.selection.as_ref().unwrap());
    assert_eq!(candidates.len(), 2);

    // 4 paragraphs vs. 1 rust code block; the lang lookup is cheaper.
    let chosen = engine.choose_best_hint(candidates, None).unwrap();
    assert_eq!(chosen, IndexHint::LangExact("rust".to_string()));
}

#[test]
fn cost_based_planner_tie_breaks_deterministically() {
    let mut store = DocumentStore::new();
    store.add_str("# Title\n\nBody\n").unwrap();
    let engine = SqlEngine::new(&store).unwrap();

    let stmts = Parser::parse_sql(
        &GenericDialect {},
        "SELECT * FROM blocks WHERE block_type = 'heading' AND depth = 1",
    )
    .unwrap();
    let Statement::Query(q) = stmts.into_iter().next().unwrap() else {
        panic!("expected query")
    };
    let SetExpr::Select(select) = q.body.as_ref() else {
        panic!("expected select")
    };
    let candidates = candidate_hints_for_where(select.selection.as_ref().unwrap());
    assert_eq!(candidates.len(), 2);

    // Both candidates match exactly one block (the single H1) with equal
    // cost, so the first-encountered candidate (BlockType) must win,
    // consistently across repeated calls.
    let first = engine.choose_best_hint(candidates.clone(), None).unwrap();
    let second = engine.choose_best_hint(candidates, None).unwrap();
    assert_eq!(first, second);
    assert_eq!(first, IndexHint::BlockType(vec![BlockType::Heading]));
}

// doc B has no code at all; A and C's rust blocks must still come through.
#[test]
fn test_sql_zone_map_skip_by_lang() {
    let store = make_multi_doc_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT content FROM blocks WHERE lang = 'rust' ORDER BY content")
        .unwrap();
    let out_text = out.text_rows();
    let contents: Vec<&str> = out_text.iter().map(|r| r[0].as_str()).collect();
    assert_eq!(contents, vec!["fn a(){}", "fn c(){}"]);
}

// depth=3 only exists in doc C; A and B (max depth 1) must be skipped.
#[test]
fn test_sql_zone_map_skip_by_depth() {
    let store = make_multi_doc_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT content FROM blocks WHERE depth = 3")
        .unwrap();
    assert_eq!(out.text_rows().len(), 1);
    assert_eq!(out.text_rows()[0][0], "C3");
}

// Only doc B has a heading named "B"; requires block_type='heading' too.
#[test]
fn test_sql_zone_map_skip_by_heading_content() {
    let store = make_multi_doc_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT content FROM blocks WHERE block_type = 'heading' AND content = 'B'")
        .unwrap();
    assert_eq!(out.text_rows().len(), 1);
    assert_eq!(out.text_rows()[0][0], "B");
}

// `id` must stay stable regardless of which documents get skipped.
#[test]
fn test_sql_zone_map_skip_preserves_block_ids() {
    let store = make_multi_doc_store();
    let engine = SqlEngine::new(&store).unwrap();
    let full = engine.execute("SELECT id, content FROM blocks").unwrap();
    let filtered = engine
        .execute("SELECT id, content FROM blocks WHERE lang = 'rust'")
        .unwrap();
    assert_eq!(filtered.text_rows().len(), 2);

    for row in &filtered.text_rows() {
        let same_id = full
            .text_rows()
            .into_iter()
            .find(|r| r[0] == row[0])
            .unwrap();
        assert_eq!(
            same_id[1], row[1],
            "id {} must reference the same block content in both queries",
            row[0]
        );
    }
}

// Zone-map skip is disabled whenever FROM has a join (see `exec_query`).
// Just checks a join with a recognized conjunct still scans normally.
#[test]
fn test_sql_zone_map_skip_disabled_for_joins() {
    let store = make_multi_doc_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "SELECT h.content, c.content FROM blocks h
             JOIN blocks c ON c.document_id = h.document_id AND c.block_type = 'code'
             WHERE h.block_type = 'heading'",
        )
        .unwrap();
    let out_text = out.text_rows();
    let headings: Vec<&str> = out_text.iter().map(|r| r[0].as_str()).collect();
    assert_eq!(headings, vec!["A", "C", "C2", "C3"]);
}

#[rstest]
#[case("SELECT COUNT(*) FROM blocks", false)]
#[case("SELECT count( * ) FROM blocks WHERE block_type = 'code'", false)]
#[case("SELECT content FROM blocks", false)]
#[case("SELECT content_hash FROM blocks", true)]
#[case("SELECT b.CONTENT_HASH FROM blocks b", true)]
#[case("SELECT * FROM blocks", true)]
#[case("SELECT b.* FROM blocks b", true)]
fn test_sql_needs_content_hash(#[case] sql: &str, #[case] expected: bool) {
    assert_eq!(
        crate::sql::parsed::column_needs_of(sql).content_hash,
        expected
    );
}

#[rstest]
#[case("SELECT content FROM blocks", false, false)]
#[case("SELECT properties FROM blocks", true, false)]
#[case("SELECT b.anchor FROM blocks b", false, true)]
#[case("SELECT * FROM blocks", true, true)]
fn test_sql_needs_properties_and_anchor(
    #[case] sql: &str,
    #[case] properties: bool,
    #[case] anchor: bool,
) {
    let needs = crate::sql::parsed::column_needs_of(sql);
    assert_eq!((needs.properties, needs.anchor), (properties, anchor));
}

#[test]
fn unreferenced_expensive_columns_are_null_and_referenced_ones_are_real() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT properties, anchor FROM blocks WHERE block_type = 'heading' LIMIT 1")
        .unwrap();
    assert!(out.text_rows()[0][0].starts_with('{'));
    assert!(!out.text_rows()[0][1].is_empty() && out.text_rows()[0][1] != "NULL");
    // A view over blocks must still see the columns its own text references.
    engine
        .execute("CREATE VIEW heads AS SELECT anchor, properties FROM blocks WHERE block_type = 'heading'")
        .unwrap();
    let out = engine.execute("SELECT anchor FROM heads LIMIT 1").unwrap();
    assert!(!out.text_rows()[0][0].is_empty() && out.text_rows()[0][0] != "NULL");
}

#[rstest::rstest]
#[case("SELECT 1", false)]
#[case("SELECT count(*) FROM documents WHERE properties->>'rank' > 5", false)]
#[case("select title from Documents order by id", false)]
#[case("SELECT * FROM blocks", true)]
#[case("SELECT * FROM links", true)]
#[case("SELECT * FROM my_view", true)]
#[case(
    "SELECT * FROM documents d JOIN blocks b ON b.document_id = d.id",
    true
)]
#[case("SELECT * FROM documents, blocks", true)]
#[case(
    "SELECT * FROM documents WHERE id IN (SELECT document_id FROM blocks)",
    true
)]
#[case("WITH x AS (SELECT * FROM blocks) SELECT * FROM documents", true)]
#[case("SELECT * FROM documents UNION SELECT * FROM documents", false)]
#[case("UPDATE blocks SET content = 'x'", true)]
#[case("SELECT title FROM documents WHERE bm25(title, 'widget') > 0", true)]
#[case("not sql", true)]
fn test_statement_needs_blocks(#[case] sql: &str, #[case] expected: bool) {
    assert_eq!(crate::sql::statement_needs_blocks(sql), expected);
}

// `lang = ''` means "no lang"; must never trigger a code-language skip.
#[test]
fn test_sql_zone_map_no_skip_on_empty_lang() {
    let store = make_multi_doc_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT content FROM blocks WHERE lang = ''")
        .unwrap();
    let out_text = out.text_rows();
    let contents: Vec<&str> = out_text.iter().map(|r| r[0].as_str()).collect();
    assert!(contents.contains(&"B"), "doc B must not be skipped");
    assert!(contents.contains(&"Paragraph"));
}

/// A pushed-down `LIMIT`/`OFFSET` must return the same rows as slicing the
/// unlimited result.
#[rstest]
#[case("SELECT DISTINCT block_type FROM blocks")]
#[case("SELECT DISTINCT * FROM blocks")]
#[case("SELECT content FROM blocks UNION ALL SELECT block_type FROM blocks")]
#[case(
    "SELECT content FROM blocks UNION ALL SELECT content FROM blocks UNION ALL SELECT 'x' AS content"
)]
#[case("SELECT content FROM blocks UNION SELECT content FROM blocks")]
#[case("SELECT * FROM (SELECT content FROM blocks) s")]
#[case("SELECT content FROM (SELECT content FROM blocks ORDER BY content) s")]
#[case("SELECT content FROM (SELECT content FROM blocks LIMIT 3) s")]
#[case("SELECT count(*) FROM (SELECT content FROM blocks) s")]
#[case("WITH p AS (SELECT content FROM blocks) SELECT * FROM p")]
#[case("WITH a AS (SELECT content FROM blocks), b AS (SELECT * FROM a) SELECT content FROM b")]
#[case("WITH a AS (SELECT content FROM blocks ORDER BY content) SELECT * FROM a")]
#[case("SELECT * FROM documents")]
#[case("SELECT * FROM links")]
#[case("SELECT block_type FROM blocks b JOIN documents d ON d.id = b.document_id")]
#[case(
    "SELECT b.content, d.id FROM blocks b JOIN documents d ON d.id = b.document_id WHERE b.pre > 0"
)]
#[case("SELECT DISTINCT d.id FROM blocks b JOIN documents d ON d.id = b.document_id")]
#[case(
    "SELECT d.id, b.content FROM documents d LEFT JOIN blocks b ON b.document_id = d.id AND b.pre > 100"
)]
#[case(
    "SELECT * FROM documents d JOIN blocks b ON b.document_id = d.id JOIN documents e ON e.id = d.id"
)]
fn test_sql_limit_pushdown_matches_unlimited(#[case] sql: &str) {
    let store = make_multi_doc_store();
    let engine = SqlEngine::new(&store).unwrap();
    let all = engine.execute(sql).unwrap();

    for (limit, offset) in [(0, 0), (1, 0), (2, 1), (4, 3), (100, 0), (1, 100)] {
        let out = engine
            .execute(&format!("{sql} LIMIT {limit} OFFSET {offset}"))
            .unwrap();
        let want: Vec<_> = all.rows.iter().skip(offset).take(limit).cloned().collect();
        assert_eq!(out.rows, want, "LIMIT {limit} OFFSET {offset}");
        assert_eq!(out.columns, all.columns);
    }
}
