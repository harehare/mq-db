use super::*;

#[test]
fn cte_basic_select_from_named_cte() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "WITH headings AS (SELECT content FROM blocks WHERE block_type = 'heading')
             SELECT content FROM headings ORDER BY content",
        )
        .unwrap();
    let out_text = out.text_rows();
    let contents: Vec<&str> = out_text.iter().map(|r| r[0].as_str()).collect();
    assert_eq!(contents, vec!["Architecture", "Doc", "Other"]);
}

#[test]
fn cte_later_cte_references_earlier_cte_in_same_with() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "WITH h AS (SELECT content FROM blocks WHERE block_type = 'heading'),
                  h2 AS (SELECT content FROM h WHERE content != 'Doc')
             SELECT content FROM h2 ORDER BY content",
        )
        .unwrap();
    let out_text = out.text_rows();
    let contents: Vec<&str> = out_text.iter().map(|r| r[0].as_str()).collect();
    assert_eq!(contents, vec!["Architecture", "Other"]);
}

#[test]
fn cte_forward_reference_to_later_cte_errors_unknown_table() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let err = engine
        .execute(
            "WITH a AS (SELECT content FROM b),
                  b AS (SELECT content FROM blocks WHERE block_type = 'heading')
             SELECT content FROM a",
        )
        .unwrap_err();
    assert!(err.to_string().contains("unknown table"));
}

#[test]
fn cte_used_in_join_both_sides() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "WITH h AS (SELECT content, document_id FROM blocks WHERE block_type = 'heading')
             SELECT a.content, b.content FROM h a JOIN h b
               ON a.document_id = b.document_id AND a.content = 'Doc' AND b.content = 'Other'",
        )
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![vec!["Doc".to_string(), "Other".to_string()]]
    );
}

#[test]
fn cte_visible_inside_subquery_in_where_clause() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "WITH h AS (SELECT content FROM blocks WHERE block_type = 'heading')
             SELECT content FROM blocks
             WHERE content = (SELECT content FROM h WHERE content = 'Doc')",
        )
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["Doc".to_string()]]);
}

#[test]
fn with_recursive_generates_number_sequence() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "WITH RECURSIVE seq AS (
               SELECT 1 AS n
               UNION ALL
               SELECT n + 1 FROM seq WHERE n < 5
             )
             SELECT n FROM seq ORDER BY n",
        )
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![
            vec!["1".to_string()],
            vec!["2".to_string()],
            vec!["3".to_string()],
            vec!["4".to_string()],
            vec!["5".to_string()],
        ]
    );
}

#[test]
fn with_recursive_union_dedupes_across_iterations() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    // Without dedup this would cycle between 1 and 2 forever; plain
    // UNION must drop the repeat and terminate.
    let out = engine
        .execute(
            "WITH RECURSIVE cyc AS (
               SELECT 1 AS n
               UNION
               SELECT mod(n, 2) + 1 FROM cyc
             )
             SELECT n FROM cyc ORDER BY n",
        )
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![vec!["1".to_string()], vec!["2".to_string()]]
    );
}

#[test]
fn with_recursive_walks_heading_ancestors_via_interval_containment() {
    let mut store = DocumentStore::new();
    store.add_str("# A\n\n## B\n\n### C\n\nLeaf\n").unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "WITH RECURSIVE ancestors AS (
               SELECT pre, post, content FROM blocks
               WHERE block_type = 'heading' AND content = 'C'
               UNION
               SELECT b.pre, b.post, b.content
               FROM blocks b, ancestors
               WHERE b.pre < ancestors.pre AND ancestors.post < b.post
                 AND b.block_type = 'heading'
             )
             SELECT content FROM ancestors ORDER BY pre",
        )
        .unwrap();
    let out_text = out.text_rows();
    let contents: Vec<&str> = out_text.iter().map(|r| r[0].as_str()).collect();
    assert_eq!(contents, vec!["A", "B", "C"]);
}

#[test]
fn with_recursive_rejects_anchor_self_reference() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let err = engine
        .execute(
            "WITH RECURSIVE r AS (
               SELECT n FROM r
               UNION ALL
               SELECT n FROM r
             )
             SELECT n FROM r",
        )
        .unwrap_err();
    assert!(err.to_string().contains("anchor"));
}

#[test]
fn with_recursive_rejects_mismatched_column_counts() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let err = engine
        .execute(
            "WITH RECURSIVE r AS (
               SELECT 1 AS n
               UNION ALL
               SELECT n, n FROM r WHERE n < 5
             )
             SELECT n FROM r",
        )
        .unwrap_err();
    assert!(err.to_string().contains("different numbers of columns"));
}

#[test]
fn with_recursive_hits_iteration_cap_with_clear_error() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let err = engine
        .execute(
            "WITH RECURSIVE r AS (
               SELECT 1 AS n
               UNION ALL
               SELECT n + 1 FROM r
             )
             SELECT n FROM r",
        )
        .unwrap_err();
    assert!(err.to_string().contains("iterations"));
}

#[test]
fn with_recursive_non_self_referencing_cte_still_works() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("WITH RECURSIVE r AS (SELECT content FROM blocks) SELECT content FROM r")
        .unwrap();
    assert!(!out.text_rows().is_empty());
}

#[test]
fn cte_name_shadows_blocks_table() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("WITH blocks AS (SELECT 'shadowed' AS content) SELECT content FROM blocks")
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["shadowed".to_string()]]);
}

#[test]
fn cte_name_collision_with_custom_table_prefers_cte() {
    let mut store = make_store();
    store
        .execute_sql_mut("CREATE TABLE notes (name TEXT)")
        .unwrap();
    store
        .execute_sql_mut("INSERT INTO notes (name) VALUES ('real')")
        .unwrap();

    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("WITH notes AS (SELECT 'cte' AS name) SELECT name FROM notes")
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["cte".to_string()]]);
}

#[test]
fn cte_shadowing_across_nested_subquery_with_same_name() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "WITH x AS (SELECT content FROM blocks WHERE content = 'Doc')
             SELECT content FROM blocks
             WHERE block_type = 'heading'
               AND (content = (WITH x AS (SELECT content FROM blocks WHERE content = 'Other') SELECT content FROM x LIMIT 1)
                    OR content = (SELECT content FROM x LIMIT 1))
             ORDER BY content",
        )
        .unwrap();
    let out_text = out.text_rows();
    let contents: Vec<&str> = out_text.iter().map(|r| r[0].as_str()).collect();
    assert_eq!(contents, vec!["Doc", "Other"]);
}

#[test]
fn cte_column_aliases_rename_columns() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("WITH t(a, b) AS (SELECT 1, 2) SELECT b, a FROM t")
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![vec!["2".to_string(), "1".to_string()]]
    );
}

#[test]
fn cte_column_alias_count_mismatch_errors() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let err = engine
        .execute("WITH t(a) AS (SELECT 1, 2) SELECT a FROM t")
        .unwrap_err();
    assert!(err.to_string().contains("column aliases"));
}

#[test]
fn recursive_cte_with_column_aliases() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "WITH RECURSIVE seq(i) AS (
               SELECT 1
               UNION ALL
               SELECT i + 1 FROM seq WHERE i < 3
             )
             SELECT i FROM seq ORDER BY i",
        )
        .unwrap();
    assert_eq!(out.text_rows().len(), 3);
}

#[test]
fn cte_and_subquery_results_keep_their_types() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();

    let out = engine
        .execute("WITH t AS (SELECT '007' AS code, 1e3 AS n) SELECT code, n FROM t")
        .unwrap();
    assert_eq!(
        out.rows,
        vec![vec![Value::str("007"), Value::Float(1000.0)]]
    );

    let out = engine
        .execute("SELECT (SELECT '007') AS code, (SELECT 2.5) AS half")
        .unwrap();
    assert_eq!(out.rows, vec![vec![Value::str("007"), Value::Float(2.5)]]);

    let out = engine
        .execute("SELECT x FROM (SELECT '1' AS x UNION SELECT 1 AS x) s ORDER BY x")
        .unwrap();
    assert_eq!(
        out.rows.len(),
        2,
        "text '1' and integer 1 are distinct rows"
    );
}

#[test]
fn ctes_give_the_same_rows_whether_read_once_or_shared() {
    let mut store = DocumentStore::new();

    for i in 0..5 {
        store.add_str(&format!("# D{i}\n\ntext {i}\n")).unwrap();
    }

    let engine = SqlEngine::new(&store).unwrap();
    let once = engine
        .execute("WITH p AS (SELECT id, content FROM blocks) SELECT id, content FROM p ORDER BY id")
        .unwrap();
    let twice = engine
        .execute(
            "WITH p AS (SELECT id, content FROM blocks) \
             SELECT a.id, a.content FROM p a JOIN p b ON a.id = b.id ORDER BY a.id",
        )
        .unwrap();
    let direct = engine
        .execute("SELECT id, content FROM blocks ORDER BY id")
        .unwrap();
    assert_eq!(once.rows, direct.rows);
    assert_eq!(twice.rows, direct.rows);
    // Referenced from a subquery as well as FROM: must not be consumed.
    let mixed = engine
        .execute(
            "WITH p AS (SELECT id FROM blocks) \
             SELECT count(*) FROM p WHERE id IN (SELECT id FROM p)",
        )
        .unwrap();
    assert_eq!(mixed.rows, vec![vec![Value::Int(direct.rows.len() as i64)]]);
}

#[test]
fn single_use_cte_shadowing_a_name_a_view_reads_stays_reusable() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("CREATE VIEW block_ids AS SELECT 1 AS id FROM blocks")
        .unwrap();
    let out = engine
        .execute(
            "WITH blocks AS (SELECT 1 AS id) \
             SELECT b.id FROM blocks b JOIN block_ids v ON b.id = v.id",
        )
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["1".to_string()]]);
}

#[rstest]
#[case("SELECT n + 1 FROM r WHERE n < 4 ORDER BY n DESC", &["4", "3", "2", "1"])]
#[case("SELECT n + 1 FROM r WHERE n < 4 ORDER BY 1 DESC LIMIT 2", &["4", "3"])]
#[case("SELECT n + 1 FROM r LIMIT 3", &["1", "2", "3"])]
#[case("SELECT n + 1 FROM r LIMIT 2 OFFSET 3", &["4", "5"])]
#[case("SELECT n + 1 FROM r LIMIT 0", &[])]
fn test_sql_recursive_cte_order_by_and_limit(#[case] term: &str, #[case] want: &[&str]) {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(&format!(
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL {term}) SELECT * FROM r"
        ))
        .unwrap();
    let got: Vec<String> = out.rows.iter().map(|r| r[0].display()).collect();
    assert_eq!(got, want);
}
