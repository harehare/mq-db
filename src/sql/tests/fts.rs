use super::*;

#[test]
fn test_sql_union_column_count_mismatch_errors() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let err = engine
        .execute("SELECT content FROM blocks UNION SELECT content, block_type FROM blocks")
        .unwrap_err();
    assert!(err.to_string().contains("column"));
}

#[test]
fn test_sql_left_join_null_extends_unmatched_rows() {
    let store = make_multi_doc_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "SELECT d.id, r.lang FROM documents d \
             LEFT JOIN blocks r ON r.document_id = d.id AND r.lang = 'rust' \
             ORDER BY d.id",
        )
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![
            vec!["0".to_string(), "rust".to_string()],
            vec!["1".to_string(), "NULL".to_string()],
            vec!["2".to_string(), "rust".to_string()],
        ]
    );

    // Anti-join: rows from the left side with no matching right row.
    let anti = engine
        .execute(
            "SELECT d.id FROM documents d \
             LEFT JOIN blocks r ON r.document_id = d.id AND r.lang = 'rust' \
             WHERE r.id IS NULL",
        )
        .unwrap();
    assert_eq!(anti.text_rows(), vec![vec!["1".to_string()]]);
}

// mq() returns NULL when program produces no output
#[test]
fn test_mq_scalar_null_on_no_match() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT mq('.h1', '## No h1 here\n') FROM blocks LIMIT 1")
        .unwrap();
    assert_eq!(out.text_rows().len(), 1);
    assert_eq!(out.text_rows()[0][0], "NULL");
}

#[test]
fn match_function_true_for_all_terms_present() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT match('The quick brown fox', 'quick fox')")
        .unwrap();
    assert_eq!(out.text_rows()[0][0], "true");
}

#[test]
fn match_function_false_if_any_term_missing() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT match('The quick brown fox', 'quick zebra')")
        .unwrap();
    assert_eq!(out.text_rows()[0][0], "false");
}

#[test]
fn match_function_case_insensitive() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT match('Rust Programming', 'rust')")
        .unwrap();
    assert_eq!(out.text_rows()[0][0], "true");
}

#[test]
fn score_function_ranks_denser_matches_higher() {
    let mut store = DocumentStore::new();
    store
        .add_str("# Doc\n\nrust rust rust other words here\n\nrust is fine\n")
        .unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "SELECT content FROM blocks WHERE block_type = 'paragraph'
             ORDER BY score(content, 'rust') DESC",
        )
        .unwrap();
    assert_eq!(out.text_rows()[0][0], "rust rust rust other words here");
}

#[test]
fn bm25_ranks_rarer_term_higher_than_common_term() {
    let mut store = DocumentStore::new();
    store
        .add_str("# Doc\n\nwidget\n\ncommon\n\ncommon\n\ncommon\n\ncommon\n")
        .unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "SELECT content FROM blocks WHERE block_type = 'paragraph'
             ORDER BY bm25(content, 'widget common') DESC LIMIT 1",
        )
        .unwrap();
    assert_eq!(out.text_rows()[0][0], "widget");
}

#[test]
fn bm25_without_bm25_in_sql_text_is_unaffected() {
    let mut store = DocumentStore::new();
    store.add_str("# Doc\n\nfoo bar\n").unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT content FROM blocks WHERE block_type = 'paragraph'")
        .unwrap();
    assert_eq!(out.text_rows()[0][0], "foo bar");
}

#[test]
fn where_match_uses_term_match_index_hint() {
    let stmts = Parser::parse_sql(
        &GenericDialect {},
        "SELECT * FROM blocks WHERE match(content, 'foo bar')",
    )
    .unwrap();
    let Statement::Query(q) = stmts.into_iter().next().unwrap() else {
        panic!("expected query")
    };
    let SetExpr::Select(select) = q.body.as_ref() else {
        panic!("expected select")
    };
    let candidates = candidate_hints_for_where(select.selection.as_ref().unwrap());
    assert_eq!(
        candidates,
        vec![IndexHint::TermMatch(vec![
            "foo".to_string(),
            "bar".to_string()
        ])]
    );
}

#[test]
fn where_match_and_block_type_combines_hints() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "SELECT content FROM blocks
             WHERE match(content, 'architecture') AND block_type = 'heading'",
        )
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["Architecture".to_string()]]);
}

#[test]
fn where_bare_match_skips_recheck_but_result_is_still_correct() {
    // "architecture" only tokenizes out of the heading block, so if the
    // recheck-skip path (bare `match()` fully covering WHERE) somehow
    // returned a false positive, this would catch it.
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT content FROM blocks WHERE match(content, 'architecture')")
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["Architecture".to_string()]]);
}

#[test]
fn trigram_store_matches_and_scores_japanese_content() {
    let mut store = DocumentStore::new();
    store.set_tokenizer(TokenizerKind::Trigram).unwrap();
    store
        .add_str("# 日記\n\n今日は良い天気です\n\n昨日は雨でした\n")
        .unwrap();
    let engine = SqlEngine::new(&store).unwrap();

    let out = engine
        .execute("SELECT content FROM blocks WHERE match(content, '良い天気')")
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![vec!["今日は良い天気です".to_string()]]
    );

    let out = engine
        .execute(
            "SELECT content FROM blocks
             WHERE block_type = 'paragraph'
             ORDER BY bm25(content, '良い天気') DESC LIMIT 1",
        )
        .unwrap();
    assert_eq!(out.text_rows()[0][0], "今日は良い天気です");
}

#[test]
fn where_bare_match_still_rechecked_when_blocks_shadowed_by_cte() {
    // A CTE named `blocks` shadows the real table, so `table_rows_with_hint`
    // never consults the TermIndex for it; the recheck-skip path must
    // not fire here, or a CTE that fabricates non-matching content would
    // slip through uncaught.
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "WITH blocks AS (SELECT 'no match here' AS content)
             SELECT content FROM blocks WHERE match(content, 'architecture')",
        )
        .unwrap();
    assert!(out.text_rows().is_empty());
}

#[test]
fn where_match_full_scan_fallback_when_query_not_literal() {
    let stmts = Parser::parse_sql(
        &GenericDialect {},
        "SELECT * FROM blocks WHERE match(content, lang)",
    )
    .unwrap();
    let Statement::Query(q) = stmts.into_iter().next().unwrap() else {
        panic!("expected query")
    };
    let SetExpr::Select(select) = q.body.as_ref() else {
        panic!("expected select")
    };
    let candidates = candidate_hints_for_where(select.selection.as_ref().unwrap());
    assert_eq!(candidates, Vec::<IndexHint>::new());
}

#[rstest]
#[case(
    "SELECT blocks.block_type, count(*), min(blocks.pre), max(blocks.post), sum(blocks.depth), \
     avg(blocks.pre), group_concat(blocks.lang), count(DISTINCT blocks.lang) \
     FROM blocks{join} WHERE blocks.pre > 0 GROUP BY blocks.block_type \
     HAVING count(*) > 0 ORDER BY count(*) DESC, blocks.block_type"
)]
#[case(
    "SELECT blocks.content FROM blocks{join} WHERE blocks.block_type <> 'code' LIMIT 2 OFFSET 1"
)]
#[case(
    "SELECT count(*), max(blocks.content), sum(blocks.pre) FROM blocks{join} WHERE blocks.pre < 0"
)]
#[case("SELECT DISTINCT blocks.block_type FROM blocks{join} ORDER BY blocks.block_type LIMIT 2")]
fn streaming_blocks_scan_matches_materialised_join(#[case] template: &str) {
    let store = make_multi_doc_store();
    let engine = SqlEngine::new(&store).unwrap();
    let streamed = engine.execute(&template.replace("{join}", "")).unwrap();
    let joined = engine
        .execute(&template.replace("{join}", " JOIN documents d ON d.id = blocks.document_id"))
        .unwrap();
    assert_eq!(streamed.text_rows(), joined.text_rows());
    assert!(!streamed.text_rows().is_empty());
}

#[test]
fn streaming_top_k_matches_full_sort_with_ties_and_offset() {
    let mut store = DocumentStore::new();

    for i in 0..120 {
        store
            .add_str(&format!("# D{i}\n\n## S{}\n\ntext {i}\n", i % 7))
            .unwrap();
    }

    let engine = SqlEngine::new(&store).unwrap();
    let full = engine
        .execute("SELECT id, content FROM blocks ORDER BY depth DESC, block_type")
        .unwrap();
    for (limit, offset) in [(1, 0), (5, 0), (10, 7), (300, 0), (400, 3)] {
        let top = engine
            .execute(&format!(
                "SELECT id, content FROM blocks ORDER BY depth DESC, block_type \
                 LIMIT {limit} OFFSET {offset}"
            ))
            .unwrap();
        let want: Vec<_> = full.rows.iter().skip(offset).take(limit).cloned().collect();
        assert_eq!(top.rows, want, "limit {limit} offset {offset}");
    }
}

#[rstest::rstest]
#[case(
    "highlight('Error handling for errors', 'error')",
    "**Error** handling for errors"
)]
#[case("highlight('a b a', 'a b', '<', '>')", "<a> <b> <a>")]
#[case("highlight('x-y', 'y', '__')", "x-__y__")]
#[case("highlight('nothing here', 'zzz')", "nothing here")]
#[case("highlight('', 'a')", "")]
#[case("highlight(NULL, 'a')", "NULL")]
#[case("highlight('İstanbul city', 'city')", "İstanbul **city**")]
#[case("snippet('one two three four five', 'four', 9)", "…ree **four** …")]
#[case("snippet('short text', 'text')", "short **text**")]
#[case("snippet('abcdefgh', 'zzz', 3)", "abc…")]
#[case("snippet('abc', 'abc', -1)", "NULL")]
fn highlight_and_snippet(#[case] expr: &str, #[case] expected: &str) {
    let store = DocumentStore::new();
    let out = SqlEngine::new(&store)
        .unwrap()
        .execute(&format!("SELECT {expr}"))
        .unwrap();
    assert_eq!(out.text_rows()[0][0], expected, "{expr}");
}

#[test]
fn highlight_follows_the_store_tokenizer_for_cjk() {
    let mut store = DocumentStore::new();
    store
        .set_tokenizer(crate::indexes::TokenizerKind::Bigram)
        .unwrap();
    store.add_str("全文検索の仕組み\n").unwrap();
    let out = SqlEngine::new(&store)
        .unwrap()
        .execute("SELECT highlight(content, '検索') FROM blocks WHERE match(content, '検索')")
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![vec!["全文**検索**の仕組み".to_string()]]
    );
}

#[rstest::rstest]
#[case("SELECT score FROM ranked")]
#[case("SELECT score FROM nested")]
#[case("WITH c AS (SELECT * FROM ranked) SELECT score FROM c")]
#[case("SELECT (SELECT max(score) FROM ranked)")]
fn bm25_in_a_view_scores_without_bm25_in_the_outer_query(#[case] sql: &str) {
    let mut store = DocumentStore::new();
    store.add_str("alpha\n\nbeta\n").unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    for view in [
        "CREATE VIEW ranked AS SELECT bm25(content, 'beta') AS score FROM blocks",
        "CREATE VIEW nested AS SELECT * FROM ranked",
    ] {
        engine.execute(view).unwrap();
    }
    let rows = engine.execute(sql).unwrap().rows;

    assert!(
        rows.iter()
            .any(|row| row[0].as_f64().is_some_and(|s| s > 0.0)),
        "{sql}: {rows:?}"
    );
}
