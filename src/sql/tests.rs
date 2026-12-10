use super::engine::SqlEngine;
use super::output::QueryOutput;
use super::plan::candidate_hints_for_where;
use super::value::Value;
use crate::DocumentStore;
use crate::block::BlockType;
use crate::indexes::{IndexHint, TokenizerKind};
use rstest::rstest;
use sqlparser::ast::{SetExpr, Statement};
use sqlparser::dialect::GenericDialect;
use sqlparser::parser::Parser;

fn make_store() -> DocumentStore {
    let mut s = DocumentStore::new();
    s.add_str(
        "# Doc\n\n## Architecture\n\nDetails\n\n```rust\nfn main(){}\n```\n\n## Other\n\nOther\n",
    )
    .unwrap();
    s
}

// Doc B (no code, depth 1) sits between two rust/depth-3 docs.
fn make_multi_doc_store() -> DocumentStore {
    let mut s = DocumentStore::new();
    s.add_str("# A\n\n```rust\nfn a(){}\n```\n").unwrap();
    s.add_str("# B\n\nParagraph\n").unwrap();
    s.add_str("# C\n\n## C2\n\n### C3\n\n```rust\nfn c(){}\n```\n")
        .unwrap();
    s
}

#[test]
fn test_sql_documents_zone_map_columns() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "SELECT block_count, max_heading_depth, code_languages, frontmatter_keys \
             FROM documents",
        )
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![vec![
            "6".to_string(),
            "2".to_string(),
            "[\"rust\"]".to_string(),
            "[]".to_string(),
        ]]
    );
}

#[test]
fn test_sql_documents_properties_column() {
    let mut store = DocumentStore::new();
    store
        .add_str("---\ntitle: T\nowner: alice\nrank: 3\ntags: [a, b]\n---\n\n# H\n")
        .unwrap();
    store.add_str("# No frontmatter\n").unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT properties FROM documents ORDER BY id")
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![
            vec![
                "{\"owner\":\"alice\",\"rank\":3,\"tags\":[\"a\",\"b\"],\"title\":\"T\"}"
                    .to_string()
            ],
            vec!["{}".to_string()],
        ]
    );
    let out = engine
        .execute("SELECT title FROM documents WHERE json_extract(properties, 'owner') = 'alice'")
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["T".to_string()]]);
}

#[test]
fn test_sql_links_table() {
    let mut store = DocumentStore::new();
    store
        .add_str(
            "# T\n\nSee [docs](https://a.com/x \"tt\") and ![img](p.png) and [ref][r].\n\n\
             - item [l2](other.md#sec)\n\n> quote [q](q.md)\n\n[r]: https://r.com\n",
        )
        .unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT kind, url, text, title FROM links ORDER BY block_id, kind")
        .unwrap();
    let row = |k: &str, u: &str, t: &str, ti: &str| {
        vec![k.to_string(), u.to_string(), t.to_string(), ti.to_string()]
    };
    assert_eq!(
        out.text_rows(),
        vec![
            row("image", "p.png", "img", ""),
            row("link", "https://a.com/x", "docs", "tt"),
            row("ref", "r", "ref", ""),
            row("link", "other.md#sec", "l2", ""),
            row("link", "q.md", "q", ""),
        ]
    );
    // The first three are in one paragraph, so one block.
    let out = engine
        .execute("SELECT count(DISTINCT block_id) FROM links WHERE kind IN ('link', 'image', 'ref') AND url NOT LIKE '%.md%'")
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["1"]]);
}

#[test]
fn test_sql_links_join_blocks() {
    let mut store = DocumentStore::new();
    store.add_str("# A\n\n[x](x.md)\n").unwrap();
    store.add_str("# B\n\nplain\n").unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "SELECT b.content FROM links l JOIN blocks b \
             ON b.document_id = l.document_id AND b.id = l.block_id",
        )
        .unwrap();
    assert_eq!(out.text_rows().len(), 1);
}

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
fn test_sql_union_column_count_mismatch_errors() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let err = engine
        .execute("SELECT content FROM blocks UNION SELECT content, block_type FROM blocks")
        .unwrap_err();
    assert!(err.to_string().contains("column"));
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

// register_table / custom table query
#[test]
fn test_custom_table_query() {
    let mut store = DocumentStore::new();
    store.register_table(
        "kv",
        vec!["key".to_string(), "value".to_string()],
        vec![
            vec!["foo".to_string(), "bar".to_string()],
            vec!["hello".to_string(), "world".to_string()],
        ],
    );
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT key, value FROM kv WHERE key = 'hello'")
        .unwrap();
    assert_eq!(out.text_rows().len(), 1);
    assert_eq!(out.text_rows()[0][1], "world");
}

// CREATE TABLE (empty) then INSERT then SELECT
#[test]
fn test_ddl_create_insert_select() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();

    // create
    engine
        .execute("CREATE TABLE notes (id TEXT, body TEXT)")
        .unwrap();
    // insert two rows
    engine
        .execute("INSERT INTO notes VALUES ('1', 'hello')")
        .unwrap();
    engine
        .execute("INSERT INTO notes VALUES ('2', 'world')")
        .unwrap();
    // select with filter
    let out = engine
        .execute("SELECT body FROM notes WHERE id = '1'")
        .unwrap();
    assert_eq!(out.text_rows().len(), 1);
    assert_eq!(out.text_rows()[0][0], "hello");
    // total rows
    let all = engine.execute("SELECT * FROM notes").unwrap();
    assert_eq!(all.text_rows().len(), 2);
}

#[test]
fn test_ddl_primary_key_rejects_null_and_duplicate() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("CREATE TABLE notes (id TEXT PRIMARY KEY, body TEXT)")
        .unwrap();
    engine
        .execute("INSERT INTO notes VALUES ('1', 'hello')")
        .unwrap();

    let dup = engine
        .execute("INSERT INTO notes VALUES ('1', 'again')")
        .unwrap_err();
    assert!(dup.to_string().contains("UNIQUE"));

    let null = engine
        .execute("INSERT INTO notes (body) VALUES ('no id')")
        .unwrap_err();
    assert!(null.to_string().contains("NOT NULL"));

    // Rejected batch must not leave partial rows committed.
    let all = engine.execute("SELECT * FROM notes").unwrap();
    assert_eq!(all.text_rows().len(), 1);
}

#[test]
fn test_ddl_table_level_unique_constraint() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("CREATE TABLE pairs (a TEXT, b TEXT, UNIQUE (a, b))")
        .unwrap();
    engine
        .execute("INSERT INTO pairs VALUES ('x', 'y')")
        .unwrap();
    // Same 'a' alone is fine; uniqueness is on the (a, b) pair.
    engine
        .execute("INSERT INTO pairs VALUES ('x', 'z')")
        .unwrap();
    let dup = engine
        .execute("INSERT INTO pairs VALUES ('x', 'y')")
        .unwrap_err();
    assert!(dup.to_string().contains("UNIQUE"));
}

// CREATE TABLE AS SELECT
#[test]
fn test_ddl_create_as_select() {
    let store = {
        let mut s = DocumentStore::new();
        s.add_str("# H1\n\n## H2\n\nParagraph\n").unwrap();
        s
    };
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute(
            "CREATE TABLE headings AS \
             SELECT block_type, content FROM blocks WHERE block_type = 'heading'",
        )
        .unwrap();
    let out = engine.execute("SELECT content FROM headings").unwrap();
    assert_eq!(out.text_rows().len(), 2);
}

#[test]
fn test_ddl_create_as_select_rejects_existing_table() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE TABLE t AS SELECT 1 AS x").unwrap();
    let err = engine
        .execute("CREATE TABLE t AS SELECT 2 AS x")
        .unwrap_err();
    assert!(err.to_string().contains("already exists"));
    // The original table must survive the rejected statement.
    let out = engine.execute("SELECT x FROM t").unwrap();
    assert_eq!(out.text_rows(), vec![vec!["1".to_string()]]);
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

#[test]
fn test_ddl_create_as_select_or_replace_overwrites() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE TABLE t AS SELECT 1 AS x").unwrap();
    engine
        .execute("CREATE OR REPLACE TABLE t AS SELECT 2 AS x")
        .unwrap();
    let out = engine.execute("SELECT x FROM t").unwrap();
    assert_eq!(out.text_rows(), vec![vec!["2".to_string()]]);
}

// DROP TABLE
#[test]
fn test_ddl_drop_table() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE TABLE tmp (x TEXT)").unwrap();
    engine.execute("DROP TABLE tmp").unwrap();
    let err = engine.execute("SELECT * FROM tmp").unwrap_err();
    assert!(err.to_string().contains("unknown table"));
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
fn test_ddl_drop_tables_multi_name_missing_is_atomic() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE TABLE a (x TEXT)").unwrap();
    let err = engine.execute("DROP TABLE a, missing").unwrap_err();
    assert!(err.to_string().contains("does not exist"));
    // 'a' must not have been dropped by the time 'missing' failed.
    engine.execute("SELECT * FROM a").unwrap();
}

#[test]
fn test_ddl_drop_views_multi_name_missing_is_atomic() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE VIEW a AS SELECT 1").unwrap();
    let err = engine.execute("DROP VIEW a, missing").unwrap_err();
    assert!(err.to_string().contains("does not exist"));
    // 'a' must not have been dropped by the time 'missing' failed.
    engine.execute("SELECT * FROM a").unwrap();
}

#[test]
fn concurrent_create_table_statements_all_survive_a_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("store.mq-db");
    DocumentStore::new().save(&db_path).unwrap();
    let store = DocumentStore::open(&db_path).unwrap();

    const N: usize = 16;
    std::thread::scope(|scope| {
        for i in 0..N {
            let store = &store;
            scope.spawn(move || {
                let engine = SqlEngine::new(store).unwrap();
                engine
                    .execute(&format!("CREATE TABLE t{i} (x INT)"))
                    .unwrap();
            });
        }
    });
    drop(store);

    let reopened = DocumentStore::open(&db_path).unwrap();
    let engine = SqlEngine::new(&reopened).unwrap();
    let out = engine.execute("SHOW TABLES").unwrap();
    for i in 0..N {
        assert!(
            out.text_rows().iter().any(|r| r[0] == format!("t{i}")),
            "table t{i} missing after reopen — a concurrent flush lost it"
        );
    }
}

#[test]
fn concurrent_create_table_and_view_with_same_name_do_not_both_win() {
    let store = DocumentStore::new();

    let barrier = std::sync::Barrier::new(2);
    let (table_result, view_result) = std::thread::scope(|scope| {
        let table_handle = scope.spawn(|| {
            let engine = SqlEngine::new(&store).unwrap();
            barrier.wait();
            engine.execute("CREATE TABLE dup (x INT)")
        });
        let view_handle = scope.spawn(|| {
            let engine = SqlEngine::new(&store).unwrap();
            barrier.wait();
            engine.execute("CREATE VIEW dup AS SELECT 1 AS x")
        });
        (table_handle.join().unwrap(), view_handle.join().unwrap())
    });

    assert_ne!(
        table_result.is_ok(),
        view_result.is_ok(),
        "exactly one of the racing CREATE TABLE / CREATE VIEW must win"
    );

    let engine = SqlEngine::new(&store).unwrap();
    let out = engine.execute("SHOW TABLES").unwrap();
    assert_eq!(
        out.text_rows().iter().filter(|r| r[0] == "dup").count(),
        1,
        "the catalog must contain exactly one 'dup' entry"
    );
}

// DESC blocks (built-in)
#[test]
fn test_desc_builtin() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine.execute("DESC blocks").unwrap();
    assert_eq!(out.columns, vec!["column", "type"]);
    assert!(out.text_rows().iter().any(|r| r[0] == "block_type"));
    assert!(out.text_rows().iter().any(|r| r[0] == "content"));
}

// DESC custom table
#[test]
fn test_desc_custom() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("CREATE TABLE meta (k TEXT, v TEXT)")
        .unwrap();
    let out = engine.execute("DESC meta").unwrap();
    assert_eq!(out.text_rows().len(), 2);
    assert_eq!(out.text_rows()[0][0], "k");
    assert_eq!(out.text_rows()[1][0], "v");
}

// SHOW TABLES
#[test]
fn test_show_tables() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE TABLE extra (a TEXT)").unwrap();
    let out = engine.execute("SHOW TABLES").unwrap();
    let out_text = out.text_rows();
    let names: Vec<&str> = out_text.iter().map(|r| r[0].as_str()).collect();
    assert!(names.contains(&"blocks"));
    assert!(names.contains(&"documents"));
    assert!(names.contains(&"extra"));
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
    let chosen = engine.choose_best_hint(candidates);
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
    let first = engine.choose_best_hint(candidates.clone());
    let second = engine.choose_best_hint(candidates);
    assert_eq!(first, second);
    assert_eq!(first, IndexHint::BlockType(vec![BlockType::Heading]));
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

// UPDATE/DELETE write-back

fn write_md(dir: &tempfile::TempDir, name: &str, content: &str) -> std::path::PathBuf {
    let path = dir.path().join(name);
    std::fs::write(&path, content).unwrap();
    path
}

#[test]
fn rollback_does_not_delete_a_table_committed_by_another_session_mid_transaction() {
    let store = DocumentStore::new();
    let began = std::sync::Barrier::new(2);
    let committed = std::sync::Barrier::new(2);

    std::thread::scope(|scope| {
        let engine_a_handle = scope.spawn(|| {
            let engine_a = SqlEngine::new(&store).unwrap();
            engine_a.execute("BEGIN").unwrap();
            began.wait();
            // Wait for the other session's CREATE TABLE to land before
            // rolling back.
            committed.wait();
            engine_a.execute("ROLLBACK").unwrap_err()
        });
        let engine_b_handle = scope.spawn(|| {
            began.wait();
            let engine_b = SqlEngine::new(&store).unwrap();
            engine_b.execute("CREATE TABLE audit (id TEXT)").unwrap();
            committed.wait();
        });
        let err = engine_a_handle.join().unwrap();
        engine_b_handle.join().unwrap();
        assert!(
            err.to_string().contains("another session"),
            "unexpected error: {err}"
        );
    });

    // The concurrently committed table must survive the rollback.
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine.execute("SHOW TABLES").unwrap();
    assert!(
        out.text_rows().iter().any(|r| r[0] == "audit"),
        "table 'audit' was deleted by an unrelated transaction's rollback"
    );
}

#[test]
fn rollback_ignores_noop_ddl_from_another_session() {
    let store = DocumentStore::new();
    let engine_a = SqlEngine::new(&store).unwrap();
    let engine_b = SqlEngine::new(&store).unwrap();
    engine_a.execute("CREATE TABLE notes (id TEXT)").unwrap();

    engine_a.execute("BEGIN").unwrap();
    engine_a.execute("INSERT INTO notes VALUES ('1')").unwrap();
    engine_b.execute("DROP TABLE IF EXISTS missing").unwrap();
    engine_b.execute("DROP VIEW IF EXISTS missing").unwrap();
    engine_b
        .execute("CREATE TABLE IF NOT EXISTS notes (id TEXT)")
        .unwrap();
    engine_b
        .execute("INSERT INTO notes SELECT * FROM notes WHERE 1 = 0")
        .unwrap();
    engine_a.execute("ROLLBACK").unwrap();

    assert_eq!(
        engine_a
            .execute("SELECT * FROM notes")
            .unwrap()
            .text_rows()
            .len(),
        0
    );
}

#[test]
fn rollback_does_not_delete_a_commit_from_another_engine_on_the_same_thread() {
    let store = DocumentStore::new();
    let engine_a = SqlEngine::new(&store).unwrap();
    let engine_b = SqlEngine::new(&store).unwrap();

    engine_a.execute("BEGIN").unwrap();
    engine_b.execute("CREATE TABLE audit (id TEXT)").unwrap();
    let err = engine_a.execute("ROLLBACK").unwrap_err();
    assert!(
        err.to_string().contains("another session"),
        "unexpected error: {err}"
    );

    let out = engine_a.execute("SHOW TABLES").unwrap();
    assert!(out.text_rows().iter().any(|r| r[0] == "audit"));
}

#[test]
fn rollback_works_across_execute_sql_mut_calls() {
    let mut store = DocumentStore::new();
    store.execute_sql_mut("BEGIN").unwrap();
    store.execute_sql_mut("CREATE TABLE t (x TEXT)").unwrap();
    store.execute_sql_mut("ROLLBACK").unwrap();

    let out = SqlEngine::new(&store)
        .unwrap()
        .execute("SHOW TABLES")
        .unwrap();
    assert!(
        out.text_rows().iter().all(|r| r[0] != "t"),
        "table 't' survived rollback"
    );
}

#[test]
fn rollback_works_across_engines_sharing_a_session() {
    let store = DocumentStore::new();
    let session = DocumentStore::new_session_id();
    let run = |sql: &str| {
        SqlEngine::with_session(&store, session)
            .unwrap()
            .execute(sql)
    };
    run("BEGIN").unwrap();
    run("CREATE TABLE t (x TEXT)").unwrap();
    run("ROLLBACK").unwrap();

    let out = SqlEngine::new(&store)
        .unwrap()
        .execute("SHOW TABLES")
        .unwrap();
    assert!(
        out.text_rows().iter().all(|r| r[0] != "t"),
        "table 't' survived rollback"
    );
}

#[test]
fn test_transaction_rolls_back_custom_table() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE TABLE notes (id TEXT)").unwrap();
    engine.execute("BEGIN").unwrap();
    engine.execute("INSERT INTO notes VALUES ('1')").unwrap();
    assert_eq!(
        engine
            .execute("SELECT * FROM notes")
            .unwrap()
            .text_rows()
            .len(),
        1
    );
    engine.execute("ROLLBACK").unwrap();
    assert_eq!(
        engine
            .execute("SELECT * FROM notes")
            .unwrap()
            .text_rows()
            .len(),
        0
    );
}

#[test]
fn test_transaction_commit_keeps_changes() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE TABLE notes (id TEXT)").unwrap();
    engine.execute("BEGIN").unwrap();
    engine.execute("INSERT INTO notes VALUES ('1')").unwrap();
    engine.execute("COMMIT").unwrap();
    assert_eq!(
        engine
            .execute("SELECT * FROM notes")
            .unwrap()
            .text_rows()
            .len(),
        1
    );
    let err = engine.execute("COMMIT").unwrap_err();
    assert!(err.to_string().contains("no transaction"));
}

#[test]
fn test_transaction_nested_begin_errors() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("BEGIN").unwrap();
    let err = engine.execute("BEGIN").unwrap_err();
    assert!(err.to_string().contains("already in progress"));
    engine.execute("ROLLBACK").unwrap();
}

#[test]
fn test_transaction_rollback_without_begin_errors() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let err = engine.execute("ROLLBACK").unwrap_err();
    assert!(err.to_string().contains("no transaction"));
}

#[test]
fn write_back_transaction_rollback_reverts_in_memory_blocks_but_flags_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Old Title\n\nBody text\n");

    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    store.execute_sql_mut("BEGIN").unwrap();
    store
        .execute_sql_mut("UPDATE blocks SET content = 'New Title' WHERE block_type = 'heading'")
        .unwrap();
    assert!(
        store.documents()[0]
            .blocks
            .iter()
            .any(|b| b.content == "New Title")
    );

    let out = store.execute_sql_mut("ROLLBACK").unwrap();
    assert!(out.text_rows()[0][0].contains("cannot be reverted"));

    assert!(
        store.documents()[0]
            .blocks
            .iter()
            .any(|b| b.content == "Old Title")
    );
    let on_disk = std::fs::read_to_string(&path).unwrap();
    assert_eq!(on_disk, "# New Title\n\nBody text\n");
}

#[test]
fn write_back_update_rewrites_heading_and_keeps_rest_of_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Old Title\n\nBody text\n");

    let mut store = DocumentStore::new();
    let doc_id = store.add_file(&path).unwrap();

    let out = store
        .execute_sql_mut("UPDATE blocks SET content = 'New Title' WHERE block_type = 'heading'")
        .unwrap();
    assert_eq!(out.text_rows()[0][0], "1");

    let on_disk = std::fs::read_to_string(&path).unwrap();
    assert_eq!(on_disk, "# New Title\n\nBody text\n");

    assert_eq!(store.documents()[0].id, doc_id);
    assert!(
        store.documents()[0]
            .blocks
            .iter()
            .any(|b| b.content == "New Title")
    );
}

#[test]
fn write_back_update_rewrites_paragraph_only() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nOld body\n\nAnother paragraph\n");

    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    store
        .execute_sql_mut("UPDATE blocks SET content = 'New body' WHERE content = 'Old body'")
        .unwrap();

    let on_disk = std::fs::read_to_string(&path).unwrap();
    assert_eq!(on_disk, "# Title\n\nNew body\n\nAnother paragraph\n");
}

#[test]
fn write_back_delete_removes_matched_block_and_blank_line() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nKeep me\n\nRemove me\n");

    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    let out = store
        .execute_sql_mut("DELETE FROM blocks WHERE content = 'Remove me'")
        .unwrap();
    assert_eq!(out.text_rows()[0][0], "1");

    let on_disk = std::fs::read_to_string(&path).unwrap();
    assert_eq!(on_disk, "# Title\n\nKeep me\n");
    assert!(
        !store.documents()[0]
            .blocks
            .iter()
            .any(|b| b.content == "Remove me")
    );
}

#[test]
fn write_back_rejects_document_with_no_source_path() {
    let mut store = DocumentStore::new();
    store.add_str("# Title\n\nBody\n").unwrap();

    let err = store
        .execute_sql_mut("UPDATE blocks SET content = 'x' WHERE block_type = 'heading'")
        .unwrap_err();
    assert!(err.to_string().contains("no source file"));
}

#[test]
fn write_back_rejects_column_other_than_content() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nBody\n");

    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    let err = store
        .execute_sql_mut("UPDATE blocks SET pre = 5 WHERE block_type = 'heading'")
        .unwrap_err();
    assert!(err.to_string().contains("'content'"));
}

#[test]
fn write_back_rejects_joins() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nBody\n");

    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    let err = store
        .execute_sql_mut(
            "UPDATE blocks b JOIN blocks c ON c.document_id = b.document_id SET b.content = 'x'",
        )
        .unwrap_err();
    assert!(err.to_string().contains("joins"));
}

#[test]
fn write_back_read_only_statements_still_work_via_execute_sql_mut() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nBody\n");

    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    let out = store
        .execute_sql_mut("SELECT content FROM blocks WHERE block_type = 'heading'")
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["Title".to_string()]]);
}

fn title_pre(store: &DocumentStore) -> String {
    SqlEngine::new(store)
        .unwrap()
        .execute("SELECT pre FROM blocks WHERE content = 'Title'")
        .unwrap()
        .text_rows()[0][0]
        .clone()
}

#[test]
fn write_back_insert_heading_after_pre_anchor() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nBody\n");

    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();
    let pre = title_pre(&store);

    let out = store
        .execute_sql_mut(&format!(
            "INSERT INTO blocks (document_id, block_type, content, depth, after_pre) VALUES (0, 'heading', 'Subsection', 2, {pre})"
        ))
        .unwrap();
    assert_eq!(out.text_rows()[0][0], "1");

    let on_disk = std::fs::read_to_string(&path).unwrap();
    assert_eq!(on_disk, "# Title\n\n## Subsection\n\nBody\n");
    assert!(
        store.documents()[0]
            .blocks
            .iter()
            .any(|b| b.content == "Subsection")
    );
}

#[test]
fn write_back_insert_paragraph_append_at_end_no_after_pre() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nBody\n");

    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    let out = store
        .execute_sql_mut(
            "INSERT INTO blocks (document_id, block_type, content) VALUES (0, 'paragraph', 'Appended')",
        )
        .unwrap();
    assert_eq!(out.text_rows()[0][0], "1");

    let on_disk = std::fs::read_to_string(&path).unwrap();
    assert_eq!(on_disk, "# Title\n\nBody\n\nAppended\n");
}

#[test]
fn write_back_insert_append_preserves_missing_trailing_newline() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("doc.md");
    std::fs::write(&path, "# Title\n\nBody").unwrap();

    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    store
        .execute_sql_mut(
            "INSERT INTO blocks (document_id, block_type, content) VALUES (0, 'paragraph', 'Appended')",
        )
        .unwrap();

    let on_disk = std::fs::read_to_string(&path).unwrap();
    assert_eq!(on_disk, "# Title\n\nBody\n\nAppended");
}

#[test]
fn write_back_insert_two_rows_same_after_pre_preserves_order() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nBody\n");

    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();
    let pre = title_pre(&store);

    store
        .execute_sql_mut(&format!(
            "INSERT INTO blocks (document_id, block_type, content, after_pre) VALUES (0, 'paragraph', 'First', {pre}), (0, 'paragraph', 'Second', {pre})"
        ))
        .unwrap();

    let on_disk = std::fs::read_to_string(&path).unwrap();
    assert_eq!(on_disk, "# Title\n\nFirst\n\nSecond\n\nBody\n");
}

#[test]
fn write_back_insert_mixed_anchors_same_document() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nBody\n");

    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();
    let pre = title_pre(&store);

    store
        .execute_sql_mut(&format!(
            "INSERT INTO blocks (document_id, block_type, content, after_pre) VALUES \
             (0, 'paragraph', 'AfterTitle', {pre}), \
             (0, 'paragraph', 'AtEnd', NULL)"
        ))
        .unwrap();

    let on_disk = std::fs::read_to_string(&path).unwrap();
    assert_eq!(on_disk, "# Title\n\nAfterTitle\n\nBody\n\nAtEnd\n");
}

#[test]
fn write_back_insert_multi_row_different_documents() {
    let dir = tempfile::tempdir().unwrap();
    let path_a = write_md(&dir, "a.md", "# A\n\nBodyA\n");
    let path_b = write_md(&dir, "b.md", "# B\n\nBodyB\n");

    let mut store = DocumentStore::new();
    store.add_file(&path_a).unwrap();
    store.add_file(&path_b).unwrap();

    let out = store
        .execute_sql_mut(
            "INSERT INTO blocks (document_id, block_type, content) VALUES \
             (0, 'paragraph', 'ExtraA'), (1, 'paragraph', 'ExtraB')",
        )
        .unwrap();
    assert_eq!(out.text_rows()[0][0], "2");

    assert_eq!(
        std::fs::read_to_string(&path_a).unwrap(),
        "# A\n\nBodyA\n\nExtraA\n"
    );
    assert_eq!(
        std::fs::read_to_string(&path_b).unwrap(),
        "# B\n\nBodyB\n\nExtraB\n"
    );
}

#[test]
fn write_back_insert_rejects_unsupported_block_type() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nBody\n");
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    let err = store
        .execute_sql_mut(
            "INSERT INTO blocks (document_id, block_type, content) VALUES (0, 'table_cell', 'x')",
        )
        .unwrap_err();
    assert!(err.to_string().contains("only supported for"));
}

#[test]
fn write_back_insert_rejects_missing_depth_for_heading() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nBody\n");
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    let err = store
        .execute_sql_mut(
            "INSERT INTO blocks (document_id, block_type, content) VALUES (0, 'heading', 'New')",
        )
        .unwrap_err();
    assert!(err.to_string().contains("depth"));
}

#[test]
fn write_back_insert_rejects_depth_for_paragraph() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nBody\n");
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    let err = store
        .execute_sql_mut(
            "INSERT INTO blocks (document_id, block_type, content, depth) VALUES (0, 'paragraph', 'New', 2)",
        )
        .unwrap_err();
    assert!(err.to_string().contains("depth"));
}

#[test]
fn write_back_insert_rejects_positional_values() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nBody\n");
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    let err = store
        .execute_sql_mut("INSERT INTO blocks VALUES (0, 'paragraph', 'New', NULL, NULL)")
        .unwrap_err();
    assert!(err.to_string().contains("column list"));
}

#[test]
fn write_back_insert_rejects_unknown_after_pre() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nBody\n");
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    let err = store
        .execute_sql_mut(
            "INSERT INTO blocks (document_id, block_type, content, after_pre) VALUES (0, 'paragraph', 'New', 999)",
        )
        .unwrap_err();
    assert!(err.to_string().contains("after_pre"));
}

#[test]
fn write_back_insert_rejects_unknown_document_id() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nBody\n");
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    let err = store
        .execute_sql_mut(
            "INSERT INTO blocks (document_id, block_type, content) VALUES (99, 'paragraph', 'New')",
        )
        .unwrap_err();
    assert!(err.to_string().contains("no such document"));
}

#[test]
fn write_back_insert_rejects_document_with_no_source_path() {
    let mut store = DocumentStore::new();
    store.add_str("# Title\n\nBody\n").unwrap();

    let err = store
        .execute_sql_mut(
            "INSERT INTO blocks (document_id, block_type, content) VALUES (0, 'paragraph', 'New')",
        )
        .unwrap_err();
    assert!(err.to_string().contains("no source file"));
}

#[test]
fn write_back_read_only_insert_into_blocks_still_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nBody\n");
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    let engine = SqlEngine::new(&store).unwrap();
    let err = engine
        .execute(
            "INSERT INTO blocks (document_id, block_type, content) VALUES (0, 'paragraph', 'New')",
        )
        .unwrap_err();
    assert!(err.to_string().contains("blocks"));
}

#[test]
fn write_back_insert_into_custom_table_still_works_via_execute_sql_mut() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nBody\n");
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    store
        .execute_sql_mut("CREATE TABLE notes (name TEXT)")
        .unwrap();
    let out = store
        .execute_sql_mut("INSERT INTO notes (name) VALUES ('hello')")
        .unwrap();
    assert_eq!(out.text_rows()[0][0], "1");
}

// EXPLAIN / EXPLAIN ANALYZE

fn explain_detail(out: &QueryOutput, step: &str) -> String {
    out.text_rows()
        .into_iter()
        .find(|r| r[0] == step)
        .unwrap_or_else(|| panic!("no EXPLAIN row for step '{step}' in {:?}", out.text_rows()))[1]
        .clone()
}

#[test]
fn explain_reports_bitmap_index_for_block_type_eq() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("EXPLAIN SELECT content FROM blocks WHERE block_type = 'heading'")
        .unwrap();
    assert_eq!(out.columns, vec!["step", "detail"]);
    assert!(explain_detail(&out, "query:where").contains("BitmapIndex"));
    assert!(explain_detail(&out, "query:zone-map").contains("not eligible"));
}

#[test]
fn explain_reports_zone_map_skip_eligibility() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("EXPLAIN SELECT content FROM blocks WHERE lang = 'rust'")
        .unwrap();
    assert!(explain_detail(&out, "query:zone-map").contains("eligible via lang"));
}

#[test]
fn explain_reports_full_scan_when_no_hint_applies() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("EXPLAIN SELECT content FROM blocks WHERE content LIKE '%foo%'")
        .unwrap();
    assert!(explain_detail(&out, "query:where").contains("full scan"));
}

#[test]
fn explain_reports_multiple_candidates_with_costs() {
    let mut store = DocumentStore::new();
    store
        .add_str("# Doc\n\nP1\n\nP2\n\nP3\n\nP4\n\n```rust\nfn main(){}\n```\n")
        .unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("EXPLAIN SELECT * FROM blocks WHERE block_type = 'paragraph' AND lang = 'rust'")
        .unwrap();
    let detail = explain_detail(&out, "query:where");
    assert!(detail.contains("est."));
    assert!(detail.contains("also considered"));
    assert!(detail.contains("HashIndex(lang = 'rust') used"));
}

#[test]
fn explain_reports_no_where_row_when_no_where_clause() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("EXPLAIN SELECT content FROM blocks")
        .unwrap();
    assert!(explain_detail(&out, "query:where").contains("full scan"));
}

#[test]
fn explain_reports_hash_join_for_equi_join() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "EXPLAIN SELECT h.content FROM blocks h
             JOIN blocks n ON n.document_id = h.document_id",
        )
        .unwrap();
    assert!(explain_detail(&out, "query:join[0]").contains("hash join"));
}

#[test]
fn explain_reports_nested_loop_for_non_equi_join() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "EXPLAIN SELECT h.content FROM blocks h
             JOIN blocks n ON n.pre = h.pre + 1",
        )
        .unwrap();
    assert!(explain_detail(&out, "query:join[0]").contains("nested loop"));
}

#[test]
fn explain_reports_group_by_order_by_and_limit() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "EXPLAIN SELECT block_type, count(*) FROM blocks
             GROUP BY block_type ORDER BY block_type LIMIT 5",
        )
        .unwrap();
    assert!(explain_detail(&out, "query:group-by").contains("1 key"));
    assert!(explain_detail(&out, "query:order-by").contains("ASC"));
    assert_eq!(explain_detail(&out, "query:limit"), "5");
}

#[test]
fn explain_describes_cte_separately_from_outer_query() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "EXPLAIN WITH headings AS (SELECT content FROM blocks WHERE block_type = 'heading')
             SELECT content FROM headings",
        )
        .unwrap();
    assert!(explain_detail(&out, "cte:headings:where").contains("BitmapIndex"));
    assert!(explain_detail(&out, "query:from").contains("headings (cte)"));
}

#[test]
fn explain_analyze_runs_query_and_reports_row_count() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("EXPLAIN ANALYZE SELECT content FROM blocks WHERE block_type = 'heading'")
        .unwrap();
    assert_eq!(explain_detail(&out, "actual:rows"), "3 row(s) returned");
    assert!(explain_detail(&out, "actual:elapsed").contains("ms"));
    assert!(
        out.text_rows()
            .iter()
            .any(|r| r[1].contains("document(s) skipped by zone map"))
    );
}

#[test]
fn explain_analyze_skips_doc_stats_for_joins() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "EXPLAIN ANALYZE SELECT h.content FROM blocks h
             JOIN blocks n ON n.document_id = h.document_id",
        )
        .unwrap();
    assert!(
        !out.text_rows()
            .iter()
            .any(|r| r[1].contains("document(s) skipped by zone map"))
    );
    assert!(explain_detail(&out, "actual:rows").contains("row(s) returned"));
}

#[test]
fn explain_rejects_non_select_statement() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let err = engine
        .execute("EXPLAIN CREATE TABLE notes (name TEXT)")
        .unwrap_err();
    assert!(err.to_string().contains("SELECT"));
}

#[test]
fn explain_under_write_back_delegates_correctly() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nBody\n");
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    let out = store
        .execute_sql_mut("EXPLAIN SELECT content FROM blocks WHERE block_type = 'heading'")
        .unwrap();
    assert!(explain_detail(&out, "query:where").contains("BitmapIndex"));
}

// CREATE VIEW / DROP VIEW

#[test]
fn create_view_then_select_reflects_current_data() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nOld Content\n");
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    store
        .execute_sql_mut(
            "CREATE VIEW paras AS SELECT content FROM blocks WHERE block_type = 'paragraph'",
        )
        .unwrap();

    let out = SqlEngine::new(&store)
        .unwrap()
        .execute("SELECT content FROM paras")
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["Old Content".to_string()]]);

    store
        .execute_sql_mut("UPDATE blocks SET content = 'New Content' WHERE content = 'Old Content'")
        .unwrap();

    let out = SqlEngine::new(&store)
        .unwrap()
        .execute("SELECT content FROM paras")
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["New Content".to_string()]]);
}

#[test]
fn create_view_rejects_builtin_name() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let err = engine
        .execute("CREATE VIEW blocks AS SELECT 1")
        .unwrap_err();
    assert!(err.to_string().contains("built-in"));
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
fn create_view_or_replace_overwrites() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE VIEW v AS SELECT 1").unwrap();
    engine
        .execute("CREATE OR REPLACE VIEW v AS SELECT 2")
        .unwrap();
    let out = engine.execute("SELECT * FROM v").unwrap();
    assert_eq!(out.text_rows(), vec![vec!["2".to_string()]]);
}

#[test]
fn create_view_rejects_name_colliding_with_custom_table() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE TABLE t (x TEXT)").unwrap();
    let err = engine.execute("CREATE VIEW t AS SELECT 1").unwrap_err();
    assert!(err.to_string().contains("table"));
}

#[test]
fn create_table_rejects_name_colliding_with_view() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE VIEW v AS SELECT 1").unwrap();
    let err = engine.execute("CREATE TABLE v (x TEXT)").unwrap_err();
    assert!(err.to_string().contains("view"));
}

#[test]
fn view_detects_circular_reference() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE VIEW a AS SELECT 1").unwrap();
    engine.execute("CREATE VIEW b AS SELECT * FROM a").unwrap();
    // At validation time this only sees b's current (non-circular)
    // definition, so it succeeds; but now a -> b -> a is a real cycle.
    engine
        .execute("CREATE OR REPLACE VIEW a AS SELECT * FROM b")
        .unwrap();

    let err = engine.execute("SELECT * FROM a").unwrap_err();
    assert!(err.to_string().contains("circular"));
}

#[test]
fn drop_view_removes_it() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE VIEW v AS SELECT 1").unwrap();
    engine.execute("DROP VIEW v").unwrap();
    let err = engine.execute("SELECT * FROM v").unwrap_err();
    assert!(err.to_string().contains("unknown table"));
}

#[test]
fn drop_view_if_exists_on_missing_is_noop() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine.execute("DROP VIEW IF EXISTS missing").unwrap();
    assert!(out.text_rows()[0][0].contains("0 view"));
}

#[test]
fn show_tables_lists_views() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE VIEW v AS SELECT 1").unwrap();
    let out = engine.execute("SHOW TABLES").unwrap();
    assert!(
        out.text_rows()
            .iter()
            .any(|r| r[0] == "v" && r[1] == "view")
    );
}

#[test]
fn desc_view_reports_query_columns() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("CREATE VIEW headings AS SELECT content, depth FROM blocks WHERE block_type = 'heading'")
        .unwrap();
    let out = engine.execute("DESC headings").unwrap();
    let out_text = out.text_rows();
    let cols: Vec<&str> = out_text.iter().map(|r| r[0].as_str()).collect();
    assert_eq!(cols, vec!["content", "depth"]);
}

#[test]
fn view_persists_across_save_and_load() {
    let dir = tempfile::tempdir().unwrap();
    let md_path = write_md(&dir, "doc.md", "# Title\n\nHello\n");
    let path = dir.path().join("test.mq-db");

    let mut store = DocumentStore::new();
    store.add_file(&md_path).unwrap();
    store
        .execute_sql_mut(
            "CREATE VIEW paras AS SELECT content FROM blocks WHERE block_type = 'paragraph'",
        )
        .unwrap();
    store.save(&path).unwrap();

    let reloaded = DocumentStore::load(&path).unwrap();
    let engine = SqlEngine::new(&reloaded).unwrap();
    let out = engine.execute("SELECT content FROM paras").unwrap();
    assert_eq!(out.text_rows(), vec![vec!["Hello".to_string()]]);

    // Still live after reload, not a frozen snapshot.
    let mut reloaded = reloaded;
    reloaded
        .execute_sql_mut("UPDATE blocks SET content = 'Updated' WHERE content = 'Hello'")
        .unwrap();
    let out = SqlEngine::new(&reloaded)
        .unwrap()
        .execute("SELECT content FROM paras")
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["Updated".to_string()]]);
}

#[test]
fn view_works_through_execute_sql_mut() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nBody\n");
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    store
        .execute_sql_mut("CREATE VIEW v AS SELECT content FROM blocks WHERE block_type = 'heading'")
        .unwrap();
    let out = store.execute_sql_mut("SELECT content FROM v").unwrap();
    assert_eq!(out.text_rows(), vec![vec!["Title".to_string()]]);
}

// read_csv() / read_json() table functions

#[test]
fn read_csv_selects_rows_with_header_as_columns() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(
        &dir,
        "people.csv",
        "name,age\n\"Ann, B\",30\n\"She said \"\"hi\"\"\",25\n",
    );
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(&format!(
            "SELECT name, age FROM read_csv('{}') ORDER BY age",
            path.display()
        ))
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![
            vec!["She said \"hi\"".to_string(), "25".to_string()],
            vec!["Ann, B".to_string(), "30".to_string()],
        ]
    );
}

#[test]
fn read_csv_supports_numeric_where_and_arithmetic() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "people.csv", "name,age\nAnn,30\nCarl,25\n");
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(&format!(
            "SELECT name, age + 1 FROM read_csv('{}') WHERE age > 26",
            path.display()
        ))
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![vec!["Ann".to_string(), "31".to_string()]]
    );
}

#[test]
fn read_csv_pads_ragged_rows_with_null() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "ragged.csv", "a,b,c\n1,2,3\n4\n");
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(&format!(
            "SELECT a, b, c FROM read_csv('{}') ORDER BY a",
            path.display()
        ))
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![
            vec!["1".to_string(), "2".to_string(), "3".to_string()],
            vec!["4".to_string(), "NULL".to_string(), "NULL".to_string()],
        ]
    );
}

#[test]
fn read_csv_rejects_missing_file_with_clear_error() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let err = engine
        .execute("SELECT * FROM read_csv('/no/such/file.csv')")
        .unwrap_err();
    assert!(err.to_string().contains("read_csv"));
}

#[test]
fn read_json_selects_rows_from_jsonl() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(
        &dir,
        "people.jsonl",
        "{\"name\":\"Ann\",\"age\":30,\"active\":true}\n{\"name\":\"Carl\",\"age\":25,\"active\":false}\n",
    );
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(&format!(
            "SELECT name, age, active FROM read_json('{}') WHERE age > 26",
            path.display()
        ))
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![vec![
            "Ann".to_string(),
            "30".to_string(),
            "true".to_string()
        ]]
    );
}

#[test]
fn read_json_unions_columns_across_varying_objects() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(
        &dir,
        "mixed.jsonl",
        "{\"name\":\"Ann\",\"age\":30}\n{\"name\":\"Carl\",\"city\":\"NYC\"}\n",
    );
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(&format!(
            "SELECT name, age, city FROM read_json('{}') ORDER BY name",
            path.display()
        ))
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![
            vec!["Ann".to_string(), "30".to_string(), "NULL".to_string()],
            vec!["Carl".to_string(), "NULL".to_string(), "NYC".to_string()],
        ]
    );
}

#[test]
fn read_json_rejects_non_object_line_with_line_number() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "bad.jsonl", "{\"a\":1}\n[1,2,3]\n");
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let err = engine
        .execute(&format!("SELECT * FROM read_json('{}')", path.display()))
        .unwrap_err();
    assert!(err.to_string().contains("line 2"));
}

#[test]
fn read_csv_works_inside_create_table_as_select() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "people.csv", "name,age\nAnn,30\n");
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute(&format!(
            "CREATE TABLE people AS SELECT * FROM read_csv('{}')",
            path.display()
        ))
        .unwrap();
    let out = engine.execute("SELECT name FROM people").unwrap();
    assert_eq!(out.text_rows(), vec![vec!["Ann".to_string()]]);
}

#[test]
fn read_table_function_rejects_unknown_name() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let err = engine
        .execute("SELECT * FROM read_parquet('/tmp/x.parquet')")
        .unwrap_err();
    assert!(err.to_string().contains("unknown table function"));
}

#[test]
fn vacuum_statement_redirects_to_cli() {
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let err = engine.execute("VACUUM").unwrap_err();
    assert!(err.to_string().contains("mq-db vacuum"));

    let mut store = DocumentStore::new();
    store.add_str("# Title\n\nBody\n").unwrap();
    let err = store.execute_sql_mut("VACUUM").unwrap_err();
    assert!(err.to_string().contains("mq-db vacuum"));
}

// ATTACH / DETACH

fn saved_store(dir: &tempfile::TempDir, name: &str, md: &str) -> std::path::PathBuf {
    let mut s = DocumentStore::new();
    s.add_str(md).unwrap();
    let path = dir.path().join(name);
    s.save(&path).unwrap();
    path
}

#[test]
fn attach_selects_rows_from_other_store() {
    let dir = tempfile::tempdir().unwrap();
    let other_path = saved_store(&dir, "other.mq-db", "# Other Doc\n\nOther body\n");

    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute(&format!(
            "ATTACH DATABASE '{}' AS other",
            other_path.display()
        ))
        .unwrap();

    let out = engine
        .execute("SELECT content FROM other.blocks WHERE block_type = 'heading'")
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["Other Doc".to_string()]]);
}

#[test]
fn attach_join_across_local_and_other_store() {
    let dir = tempfile::tempdir().unwrap();
    let other_path = saved_store(&dir, "other.mq-db", "# Other Doc\n\nOther body\n");

    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute(&format!(
            "ATTACH DATABASE '{}' AS other",
            other_path.display()
        ))
        .unwrap();

    let out = engine
        .execute(
            "SELECT b.content, o.content FROM blocks b JOIN other.blocks o \
             ON b.block_type = o.block_type WHERE b.block_type = 'heading'",
        )
        .unwrap();
    assert!(!out.text_rows().is_empty());
}

#[test]
fn attach_match_uses_other_stores_tokenizer() {
    let dir = tempfile::tempdir().unwrap();
    let mut other = DocumentStore::new();
    other.set_tokenizer(TokenizerKind::Trigram).unwrap();
    other.add_str("# Doc\n\n今日は良い天気です\n").unwrap();
    let other_path = dir.path().join("other.mq-db");
    other.save(&other_path).unwrap();

    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute(&format!(
            "ATTACH DATABASE '{}' AS other",
            other_path.display()
        ))
        .unwrap();

    let out = engine
        .execute("SELECT content FROM other.blocks WHERE match(content, '良い天気')")
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![vec!["今日は良い天気です".to_string()]]
    );
}

#[test]
fn attach_match_on_non_driving_joined_table_uses_its_own_tokenizer() {
    let dir = tempfile::tempdir().unwrap();
    let mut other = DocumentStore::new();
    other.set_tokenizer(TokenizerKind::Trigram).unwrap();
    other.add_str("# Doc\n\n今日は良い天気です\n").unwrap();
    let other_path = dir.path().join("other.mq-db");
    other.save(&other_path).unwrap();

    // Driving table `b` is the local (Word-tokenized) store; the
    // matched column belongs to the non-driving joined `other` table.
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute(&format!(
            "ATTACH DATABASE '{}' AS other",
            other_path.display()
        ))
        .unwrap();

    let out = engine
        .execute(
            "SELECT o.content FROM blocks b JOIN other.blocks o \
             ON b.block_type = o.block_type \
             WHERE match(o.content, '良い天気')",
        )
        .unwrap();
    assert!(!out.text_rows().is_empty());
    assert!(
        out.text_rows()
            .iter()
            .all(|r| r == &vec!["今日は良い天気です".to_string()])
    );
}

#[test]
fn attach_bm25_on_non_driving_joined_table_uses_its_own_corpus() {
    let dir = tempfile::tempdir().unwrap();
    let mut other = DocumentStore::new();
    other.set_tokenizer(TokenizerKind::Trigram).unwrap();
    other.add_str("# Doc\n\n今日は良い天気です\n").unwrap();
    let other_path = dir.path().join("other.mq-db");
    other.save(&other_path).unwrap();

    // Driving table `b` is the local (Word-tokenized) store; `bm25()`
    // scores content from the non-driving joined `other` table, so it
    // must use `other`'s own corpus stats/tokenizer, not the local one.
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute(&format!(
            "ATTACH DATABASE '{}' AS other",
            other_path.display()
        ))
        .unwrap();

    let out = engine
        .execute(
            "SELECT bm25(o.content, '良い天気') FROM blocks b \
             JOIN other.blocks o ON b.block_type = o.block_type \
             WHERE o.block_type = 'paragraph'",
        )
        .unwrap();
    assert!(!out.text_rows().is_empty());
    for row in &out.text_rows() {
        let score: f64 = row[0].parse().unwrap();
        assert!(score > 0.0, "expected positive bm25 score, got {score}");
    }
}

#[test]
fn attach_match_on_wrapped_joined_column_uses_its_own_tokenizer() {
    let dir = tempfile::tempdir().unwrap();
    let mut other = DocumentStore::new();
    other.set_tokenizer(TokenizerKind::Trigram).unwrap();
    other.add_str("# Doc\n\n今日は良い天気です\n").unwrap();
    let other_path = dir.path().join("other.mq-db");
    other.save(&other_path).unwrap();

    // Same table setup as `attach_match_on_non_driving_joined_table_uses_its_own_tokenizer`,
    // but the reference to `o.content` is wrapped in `lower(...)` instead
    // of appearing bare; it must still resolve to `other`'s tokenizer.
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute(&format!(
            "ATTACH DATABASE '{}' AS other",
            other_path.display()
        ))
        .unwrap();

    let out = engine
        .execute(
            "SELECT o.content FROM blocks b JOIN other.blocks o \
             ON b.block_type = o.block_type \
             WHERE match(lower(o.content), '良い天気')",
        )
        .unwrap();
    assert!(!out.text_rows().is_empty());
    assert!(
        out.text_rows()
            .iter()
            .all(|r| r == &vec!["今日は良い天気です".to_string()])
    );
}

#[test]
fn attach_view_bm25_does_not_reuse_local_corpus() {
    let dir = tempfile::tempdir().unwrap();
    let mut other = DocumentStore::new();
    other.set_tokenizer(TokenizerKind::Trigram).unwrap();
    other.add_str("# Doc\n\n今日は良い天気です\n").unwrap();
    {
        let view_engine = SqlEngine::new(&other).unwrap();
        view_engine
            .execute(
                "CREATE VIEW ranked AS SELECT block_type, bm25(content, '良い天気') AS score FROM blocks",
            )
            .unwrap();
    }
    let other_path = dir.path().join("other.mq-db");
    other.save(&other_path).unwrap();

    // The outer, local (Word-tokenized) query's own `bm25()` call caches
    // its corpus under the top-level engine's key first; `other.ranked`'s
    // own unqualified `bm25()` then runs in a nested `SqlEngine` and must
    // not receive that cached local corpus.
    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute(&format!(
            "ATTACH DATABASE '{}' AS other",
            other_path.display()
        ))
        .unwrap();

    let out = engine
        .execute(
            "SELECT r.score FROM blocks b JOIN other.ranked r \
             ON b.block_type = r.block_type \
             WHERE bm25(b.content, 'Details') >= 0 AND r.block_type = 'paragraph'",
        )
        .unwrap();
    assert!(!out.text_rows().is_empty());
    for row in &out.text_rows() {
        let score: f64 = row[0].parse().unwrap();
        assert!(score > 0.0, "expected positive bm25 score, got {score}");
    }
}

#[test]
fn detach_makes_alias_unknown_again() {
    let dir = tempfile::tempdir().unwrap();
    let other_path = saved_store(&dir, "other.mq-db", "# Other Doc\n\nOther body\n");

    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute(&format!(
            "ATTACH DATABASE '{}' AS other",
            other_path.display()
        ))
        .unwrap();
    engine.execute("DETACH other").unwrap();

    let err = engine.execute("SELECT * FROM other.blocks").unwrap_err();
    assert!(err.to_string().contains("unknown database"));

    let err = engine.execute("DETACH other").unwrap_err();
    assert!(err.to_string().contains("not attached"));
}

#[test]
fn attach_rejects_duplicate_alias() {
    let dir = tempfile::tempdir().unwrap();
    let other_path = saved_store(&dir, "other.mq-db", "# Other Doc\n\nOther body\n");

    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    let attach_sql = format!("ATTACH DATABASE '{}' AS other", other_path.display());
    engine.execute(&attach_sql).unwrap();

    let err = engine.execute(&attach_sql).unwrap_err();
    assert!(err.to_string().contains("already attached"));
}

#[test]
fn attach_does_not_block_a_concurrent_writer_on_the_same_file() {
    let dir = tempfile::tempdir().unwrap();
    let other_path = saved_store(&dir, "other.mq-db", "# Other Doc\n\nOther body\n");

    let _writer = DocumentStore::open(&other_path).unwrap();

    let store = make_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute(&format!(
            "ATTACH DATABASE '{}' AS other",
            other_path.display()
        ))
        .unwrap();

    let result = engine.execute("SELECT content FROM other.blocks").unwrap();
    assert!(!result.text_rows().is_empty());
}

#[test]
fn qualified_writes_to_attached_store_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let other_path = saved_store(&dir, "other.mq-db", "# Other Doc\n\nOther body\n");

    let mut store = make_store();
    {
        let engine = SqlEngine::new(&store).unwrap();
        engine
            .execute(&format!(
                "ATTACH DATABASE '{}' AS other",
                other_path.display()
            ))
            .unwrap();
    }

    let err = SqlEngine::new(&store)
        .unwrap()
        .execute("CREATE TABLE other.t (a TEXT)")
        .unwrap_err();
    assert!(err.to_string().contains("not supported"));

    let err = store
        .execute_sql_mut("UPDATE other.blocks SET content = 'x' WHERE block_type = 'heading'")
        .unwrap_err();
    assert!(err.to_string().contains("not supported"));

    let err = store
        .execute_sql_mut("INSERT INTO other.blocks (block_type, content) VALUES ('paragraph', 'x')")
        .unwrap_err();
    assert!(err.to_string().contains("not supported"));
}

#[rstest::rstest]
#[case(r#"{"a":"x","n":3,"f":1.5,"b":true}"#, "a", "x")]
#[case(r#"{"a":"x","n":3,"f":1.5,"b":true}"#, "$.n", "3")]
#[case(r#"{"a":"x","n":3,"f":1.5,"b":true}"#, "f", "1.5")]
#[case(r#"{"a":"x","n":3,"f":1.5,"b":true}"#, "b", "true")]
#[case(r#"{"a":{"b":{"c":"deep"}}}"#, "$.a.b.c", "deep")]
#[case(r#"{"tags":["x","y"]}"#, "tags[1]", "y")]
#[case(r#"{"tags":["x","y"]}"#, "$.tags", r#"["x","y"]"#)]
#[case(r#"{"a":"say \"hi\", ok"}"#, "a", r#"say "hi", ok"#)]
#[case(r#"{"a":"x"}"#, "b", "NULL")]
#[case(r#"{"a":"x"}"#, "a.b", "NULL")]
#[case(r#"{"tags":["x"]}"#, "tags[5]", "NULL")]
#[case("not json", "a", "NULL")]
fn test_sql_json_extract(#[case] json: &str, #[case] path: &str, #[case] expected: &str) {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let json = json.replace('\'', "\'\'");
    let out = engine
        .execute(&format!("SELECT json_extract('{json}', '{path}')"))
        .unwrap();
    assert_eq!(out.text_rows()[0][0], expected);
}

#[rstest::rstest]
#[case(r#"'{"a":"x","n":3}'->>'a'"#, "x")]
#[case(r#"'{"a":"x","n":3}'->'a'"#, r#""x""#)]
#[case(r#"'{"a":"x","n":3}'->>'n'"#, "3")]
#[case(r#"'{"a":{"b":[10,20]}}'->'a'->'b'->>1"#, "20")]
#[case(r#"'{"a":{"b":{"c":"deep"}}}'->'a'->'b'->>'c'"#, "deep")]
#[case(r#"'{"tags":["x","y"]}'->'tags'"#, r#"["x","y"]"#)]
#[case(r#"'{"a":"x"}'->>'missing'"#, "NULL")]
#[case(r#"'[1,2]'->>5"#, "NULL")]
#[case("'not json'->>'a'", "NULL")]
#[case(r#"CAST('{"n":"42"}'->>'n' AS INTEGER) + 1"#, "43")]
#[case("CAST('3.9' AS INTEGER)", "3")]
#[case("CAST('abc' AS INTEGER)", "NULL")]
#[case("CAST(2 AS FLOAT)", "2")]
#[case("CAST(7 AS TEXT)", "7")]
#[case("CAST('true' AS BOOLEAN)", "true")]
#[case("CAST(NULL AS INTEGER)", "NULL")]
#[case("CAST('18446744073709551615' AS INTEGER)", "NULL")]
#[case("CAST('9223372036854775807' AS INTEGER)", "9223372036854775807")]
#[case("CAST('-9223372036854775808' AS INTEGER)", "-9223372036854775808")]
#[case("CAST('-9223372036854775809' AS INTEGER)", "NULL")]
#[case("CAST('1e30' AS INTEGER)", "NULL")]
#[case("CAST('-3.9' AS INTEGER)", "-3")]
#[case("CAST('18446744073709551616' AS FLOAT)", "18446744073709552000")]
#[case("'18446744073709551616' / 2", "9223372036854776000")]
#[case("'18446744073709551616' + 0", "18446744073709552000")]
fn test_sql_json_arrow_and_cast(#[case] expr: &str, #[case] expected: &str) {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine.execute(&format!("SELECT {expr}")).unwrap();
    assert_eq!(out.text_rows()[0][0], expected);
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

#[test]
fn test_sql_properties_arrow_filter() {
    let mut store = DocumentStore::new();
    store
        .add_str("---\ntitle: A\nrank: 3\n---\n\n# A\n")
        .unwrap();
    store
        .add_str("---\ntitle: B\nrank: 1\n---\n\n# B\n")
        .unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT properties->>'title' FROM documents WHERE properties->>'rank' > 2")
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["A".to_string()]]);
}

#[test]
fn test_sql_properties_json_escapes_control_characters() {
    let mut store = DocumentStore::new();
    store
        .add_str("---\ntitle: \"a\\nb\\tc \\\"q\\\"\"\n---\n\n# H\n")
        .unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT json_extract(properties, 'title') FROM documents")
        .unwrap();
    assert_eq!(out.text_rows()[0][0], "a\nb\tc \"q\"");
}

#[test]
fn test_sql_json_output_escapes_control_characters() {
    let mut store = DocumentStore::new();
    store.add_str("# H\n\n```\na\tb\n```\n").unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT content FROM blocks WHERE block_type = 'code'")
        .unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&out.to_json()).unwrap();
    assert_eq!(parsed[0]["content"], "a\tb");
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

#[rstest::rstest]
#[case("cosine_similarity('[1,0]', '[1,0]')", "1")]
#[case("cosine_similarity('[1,0]', '[0,1]')", "0")]
#[case("cosine_similarity('[3,4]', '[3,4]')", "1")]
#[case("dot_product('[1,2,3]', '[4,5,6]')", "32")]
#[case("l2_distance('[0,0]', '[3,4]')", "5")]
#[case("COSINE_SIMILARITY('[1,0]', '[1,0]')", "1")]
#[case("cosine_similarity('[1,0]', '[1,0,0]')", "NULL")]
#[case("cosine_similarity('[0,0]', '[1,0]')", "NULL")]
#[case("cosine_similarity('[]', '[]')", "NULL")]
#[case("cosine_similarity('[1,\"a\"]', '[1,0]')", "NULL")]
#[case("cosine_similarity('not json', '[1,0]')", "NULL")]
#[case("dot_product('[+1,02]', '[3,4]')", "NULL")]
#[case("dot_product('[.5,1.]', '[3,4]')", "NULL")]
#[case("dot_product('[1,2,]', '[3,4]')", "NULL")]
#[case("cosine_similarity(NULL, '[1,0]')", "NULL")]
fn test_sql_vector_functions(#[case] expr: &str, #[case] expected: &str) {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine.execute(&format!("SELECT {expr}")).unwrap();
    assert_eq!(out.text_rows()[0][0], expected, "{expr}");
}

#[test]
fn test_sql_nearest_by_embedding() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("CREATE TABLE emb (name TEXT, embedding TEXT)")
        .unwrap();
    engine
        .execute("INSERT INTO emb VALUES ('x', '[1,0]'), ('y', '[0,1]'), ('xy', '[0.7,0.7]')")
        .unwrap();
    let out = engine
        .execute(
            "SELECT name FROM emb \
             ORDER BY cosine_similarity(embedding, '[0.1,1]') DESC LIMIT 2",
        )
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![vec!["y".to_string()], vec!["xy".to_string()]]
    );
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

#[test]
fn test_sql_join_custom_table_text_key_to_block_id() {
    let mut store = DocumentStore::new();
    store.add_str("# One\n\nalpha\n\n# Two\n\nbeta\n").unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("CREATE TABLE emb (block_id INTEGER, embedding TEXT)")
        .unwrap();
    engine
        .execute("INSERT INTO emb VALUES (1, '[1,0]'), (3, '[0,1]'), (0, '[0.7,0.7]')")
        .unwrap();
    // blocks: 0=One 1=alpha 2=Two 3=beta
    let out = engine
        .execute(
            "SELECT b.content FROM emb e JOIN blocks b ON b.id = e.block_id \
             ORDER BY cosine_similarity(e.embedding, '[0.1,1]') DESC LIMIT 2",
        )
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![vec!["beta".to_string()], vec!["One".to_string()]]
    );
}

#[test]
fn test_sql_embeddings_keyed_by_content_hash() {
    let hash_of = |md: &str, content: &str| {
        let mut store = DocumentStore::new();
        store.add_str(md).unwrap();
        let engine = SqlEngine::new(&store).unwrap();
        engine
            .execute(&format!(
                "SELECT content_hash FROM blocks WHERE content = '{content}'"
            ))
            .unwrap()
            .text_rows()[0][0]
            .clone()
    };
    let alpha = hash_of("# One\n\nalpha\n", "alpha");

    // `alpha` moved behind new content; `beta` has no embedding yet.
    let mut store = DocumentStore::new();
    store
        .add_str("# New\n\nintro\n\n# One\n\nalpha\n\n# Two\n\nbeta\n")
        .unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("CREATE TABLE emb (content_hash TEXT, embedding TEXT)")
        .unwrap();
    engine
        .execute(&format!("INSERT INTO emb VALUES ('{alpha}', '[1,0]')"))
        .unwrap();

    let found = engine
        .execute(
            "SELECT b.content FROM emb e JOIN blocks b ON b.content_hash = e.content_hash \
             ORDER BY cosine_similarity(e.embedding, '[1,0]') DESC",
        )
        .unwrap();
    assert_eq!(found.text_rows(), vec![vec!["alpha".to_string()]]);

    let missing = engine
        .execute(
            "SELECT b.content FROM blocks b \
             LEFT JOIN emb e ON b.content_hash = e.content_hash \
             WHERE b.block_type = 'paragraph' AND e.content_hash IS NULL ORDER BY b.pre",
        )
        .unwrap();
    assert_eq!(
        missing.text_rows(),
        vec![vec!["intro".to_string()], vec!["beta".to_string()]]
    );
}

fn anchors_of(md: &str) -> Vec<(String, String)> {
    let mut store = DocumentStore::new();
    store.add_str(md).unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("SELECT content, anchor FROM blocks ORDER BY pre")
        .unwrap()
        .text_rows()
        .into_iter()
        .map(|r| (r[0].clone(), r[1].clone()))
        .collect()
}

#[test]
fn test_sql_block_anchor_paths() {
    let got = anchors_of(
        "intro\n\n# Guide\n\ntext\n\n## Install\n\na\n\n```sh\nx\n```\n\n## Install\n\nb\n\n# Guide\n\nc\n",
    );
    let anchors: Vec<&str> = got.iter().map(|(_, a)| a.as_str()).collect();
    assert_eq!(
        anchors,
        vec![
            "::paragraph:1",
            "guide",
            "guide::paragraph:1",
            "guide/install",
            "guide/install::paragraph:1",
            "guide/install::code:1",
            "guide/install-2",
            "guide/install-2::paragraph:1",
            "guide-2",
            "guide-2::paragraph:1",
        ]
    );
}

#[test]
fn test_sql_block_anchor_survives_unrelated_edits() {
    let before = anchors_of("# A\n\none\n\n# B\n\ntwo\n");
    let after = anchors_of("# New\n\nx\n\n# A\n\none\n\nmore\n\n# B\n\ntwo\n");
    let find = |v: &[(String, String)], c: &str| v.iter().find(|(x, _)| x == c).unwrap().1.clone();
    assert_eq!(find(&before, "two"), find(&after, "two"));
    assert_eq!(find(&before, "one"), find(&after, "one"));
}

#[test]
fn test_sql_content_hash_depends_on_type_and_content_only() {
    let mut store = DocumentStore::new();
    store
        .add_str("# A\n\nsame\n\n# B\n\nsame\n\nother\n")
        .unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let rows = engine
        .execute(
            "SELECT content, content_hash FROM blocks WHERE block_type = 'paragraph' ORDER BY pre",
        )
        .unwrap()
        .text_rows();
    assert_eq!(rows[0][1], rows[1][1]);
    assert_ne!(rows[0][1], rows[2][1]);
    // SHA-256 of "paragraph\0same"; a change here invalidates stored keys.
    assert_eq!(
        rows[0][1],
        "01d3ea3eebc4f7fbc779042206127485e0a9d81e8d4ca3efca038f1fda5ab3c1"
    );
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
    assert_eq!(super::parsed::column_needs_of(sql).content_hash, expected);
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
    let needs = super::parsed::column_needs_of(sql);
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

#[test]
fn test_sql_content_hash_through_view_and_wildcard() {
    let mut store = DocumentStore::new();
    store.add_str("# A\n\nsame\n").unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("CREATE VIEW all_blocks AS SELECT * FROM blocks")
        .unwrap();
    for sql in [
        "SELECT content_hash FROM blocks WHERE block_type = 'paragraph'",
        "SELECT content_hash FROM all_blocks WHERE block_type = 'paragraph'",
        "WITH t AS (SELECT content_hash AS h FROM blocks WHERE block_type = 'paragraph') SELECT h FROM t",
    ] {
        let rows = engine.execute(sql).unwrap().text_rows();
        assert_eq!(rows[0][0].len(), 64, "{sql}");
    }
    let out = engine
        .execute("SELECT * FROM blocks WHERE block_type = 'paragraph'")
        .unwrap();
    let i = out
        .columns
        .iter()
        .position(|c| c == "content_hash")
        .unwrap();
    assert_eq!(out.text_rows()[0][i].len(), 64);
}

#[test]
fn test_sql_distinct_content_hash() {
    let mut store = DocumentStore::new();
    store.add_str("# A\n\nsame\n\n# B\n\nsame\n").unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT DISTINCT content_hash, content FROM blocks WHERE block_type = 'paragraph'")
        .unwrap();
    assert_eq!(out.text_rows().len(), 1);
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

fn people_engine_store() -> DocumentStore {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("CREATE TABLE p (id INTEGER PRIMARY KEY, name TEXT NOT NULL, age INTEGER)")
        .unwrap();
    engine
        .execute("INSERT INTO p VALUES (1, 'ann', 30), (2, 'bob', 25), (3, 'cy', 41)")
        .unwrap();
    store
}

fn names(store: &DocumentStore) -> Vec<String> {
    SqlEngine::new(store)
        .unwrap()
        .execute("SELECT name FROM p ORDER BY id")
        .unwrap()
        .text_rows()
        .into_iter()
        .map(|r| r[0].clone())
        .collect()
}

#[test]
fn test_sql_update_custom_table() {
    let store = people_engine_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("UPDATE p SET name = 'ANN', age = age + 1 WHERE id = 1")
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["1".to_string()]]);
    let out = engine
        .execute("SELECT name, age FROM p WHERE id = 1")
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![vec!["ANN".to_string(), "31".to_string()]]
    );
    assert_eq!(names(&store), vec!["ANN", "bob", "cy"]);
}

#[test]
fn test_sql_update_all_rows_and_swap_uses_old_values() {
    let store = people_engine_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE TABLE s (a TEXT, b TEXT)").unwrap();
    engine.execute("INSERT INTO s VALUES ('x', 'y')").unwrap();
    engine.execute("UPDATE s SET a = b, b = a").unwrap();
    let out = engine.execute("SELECT a, b FROM s").unwrap();
    assert_eq!(
        out.text_rows(),
        vec![vec!["y".to_string(), "x".to_string()]]
    );
}

#[test]
fn test_sql_delete_custom_table() {
    let store = people_engine_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine.execute("DELETE FROM p WHERE age > 28").unwrap();
    assert_eq!(out.text_rows(), vec![vec!["2".to_string()]]);
    assert_eq!(names(&store), vec!["bob"]);
    let out = engine.execute("DELETE FROM p").unwrap();
    assert_eq!(out.text_rows(), vec![vec!["1".to_string()]]);
    assert!(names(&store).is_empty());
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
fn test_sql_update_enforces_constraints_and_leaves_table_unchanged() {
    let store = people_engine_store();
    let engine = SqlEngine::new(&store).unwrap();
    let err = engine
        .execute("UPDATE p SET name = '' WHERE id = 2")
        .unwrap_err()
        .to_string();
    assert!(err.contains("NOT NULL"), "{err}");
    let err = engine
        .execute("UPDATE p SET id = 1 WHERE id = 3")
        .unwrap_err()
        .to_string();
    assert!(err.contains("UNIQUE"), "{err}");
    assert_eq!(names(&store), vec!["ann", "bob", "cy"]);
}

#[test]
fn test_sql_update_unknown_column_and_table() {
    let store = people_engine_store();
    let engine = SqlEngine::new(&store).unwrap();
    assert!(engine.execute("UPDATE p SET nope = 1").is_err());
    assert!(engine.execute("UPDATE nope SET a = 1").is_err());
    assert!(engine.execute("DELETE FROM nope").is_err());
}

#[test]
fn test_sql_update_delete_reject_built_in_tables_without_write_back() {
    let mut store = DocumentStore::new();
    store.add_str("# A\n\nx\n").unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    for sql in [
        "UPDATE blocks SET content = 'y'",
        "DELETE FROM blocks",
        "DELETE FROM documents",
    ] {
        let err = engine.execute(sql).unwrap_err().to_string();
        assert!(err.contains("built-in"), "{sql}: {err}");
    }
}

#[test]
fn test_sql_update_delete_roll_back_with_transaction() {
    let store = people_engine_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("BEGIN").unwrap();
    engine.execute("DELETE FROM p WHERE id = 1").unwrap();
    engine
        .execute("UPDATE p SET name = 'zz' WHERE id = 2")
        .unwrap();
    assert_eq!(names(&store), vec!["zz", "cy"]);
    engine.execute("ROLLBACK").unwrap();
    assert_eq!(names(&store), vec!["ann", "bob", "cy"]);
}

#[rstest::rstest]
#[case("UPDATE blocks SET content = 'x'", true)]
#[case("DELETE FROM blocks WHERE id = 1", true)]
#[case("INSERT INTO blocks VALUES (1)", true)]
#[case("UPDATE p SET name = 'x'", false)]
#[case("DELETE FROM p", false)]
#[case("INSERT INTO p VALUES (1)", false)]
#[case("SELECT * FROM blocks", false)]
#[case("UPDATE", false)]
fn test_statement_needs_write_back(#[case] sql: &str, #[case] expected: bool) {
    assert_eq!(super::statement_needs_write_back(sql), expected, "{sql}");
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
fn create_view_with_column_list() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("CREATE VIEW v (x, y) AS SELECT 1, 2")
        .unwrap();
    let out = engine.execute("SELECT y, x FROM v").unwrap();
    assert_eq!(
        out.text_rows(),
        vec![vec!["2".to_string(), "1".to_string()]]
    );
    let err = engine
        .execute("CREATE VIEW w (x) AS SELECT 1, 2")
        .unwrap_err();
    assert!(err.to_string().contains("column names"));
}

#[test]
fn write_back_update_code_block_keeps_lang_and_fence() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(
        &dir,
        "doc.md",
        "# Title\n\n```rust\nfn main() {}\n```\n\nTail\n",
    );
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    store
        .execute_sql_mut("UPDATE blocks SET content = 'fn other() {}' WHERE block_type = 'code'")
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "# Title\n\n```rust\nfn other() {}\n```\n\nTail\n"
    );
}

#[test]
fn write_back_update_code_block_with_backticks_uses_longer_fence() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# T\n\n```md\nx\n```\n");
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    store
        .execute_sql_mut("UPDATE blocks SET content = '```inner```' WHERE block_type = 'code'")
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "# T\n\n````md\n```inner```\n````\n"
    );
    let code = store.documents()[0]
        .blocks
        .iter()
        .find(|b| b.block_type == crate::block::BlockType::Code)
        .unwrap();
    assert_eq!(code.content, "```inner```");
}

#[test]
fn write_back_update_blockquote() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# T\n\n> old\n");
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    store
        .execute_sql_mut("UPDATE blocks SET content = 'new' WHERE block_type = 'blockquote'")
        .unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "# T\n\n> new\n");
}

#[test]
fn write_back_insert_code_block_with_lang() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nBody\n");
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    store
        .execute_sql_mut(
            "INSERT INTO blocks (document_id, block_type, content, lang) \
             VALUES (0, 'code', 'let x = 1;', 'rust')",
        )
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "# Title\n\nBody\n\n```rust\nlet x = 1;\n```\n"
    );
}

#[test]
fn write_back_insert_lang_only_valid_for_code() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n");
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    let err = store
        .execute_sql_mut(
            "INSERT INTO blocks (document_id, block_type, content, lang) \
             VALUES (0, 'paragraph', 'x', 'rust')",
        )
        .unwrap_err();
    assert!(err.to_string().contains("lang is only valid"));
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
fn write_back_where_in_subquery_uses_the_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# Title\n\nKeep\n\nDrop me\n");
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();
    let out = store
        .execute_sql_mut(
            "DELETE FROM blocks WHERE content IN \
             (SELECT content FROM blocks WHERE content = 'Drop me')",
        )
        .unwrap();
    assert_eq!(out.text_rows()[0][0], "1");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "# Title\n\nKeep\n");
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

/// Runs `sql` with write-back against a file holding `md`; returns the file
/// afterwards, and the store.
fn write_back(md: &str, sql: &str) -> (String, DocumentStore) {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", md);
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();
    store.execute_sql_mut(sql).unwrap();
    let out = std::fs::read_to_string(&path).unwrap();
    (out, store)
}

fn write_back_err(md: &str, sql: &str) -> (String, String) {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", md);
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();
    let err = store.execute_sql_mut(sql).unwrap_err().to_string();
    (err, std::fs::read_to_string(&path).unwrap())
}

fn contents(store: &DocumentStore, block_type: &str) -> Vec<String> {
    store.documents()[0]
        .blocks
        .iter()
        .filter(|b| b.block_type.as_str() == block_type)
        .map(|b| b.content.clone())
        .collect()
}

#[test]
fn write_back_update_list_item_keeps_marker_checkbox_and_indent() {
    let md = "# T\n\n- one\n- two\n\n1. first\n2. [x] done\n   - nested\n";
    let (out, store) = write_back(
        md,
        "UPDATE blocks SET content = '2' WHERE block_type = 'list' AND content = 'two'",
    );
    assert_eq!(
        out,
        "# T\n\n- one\n- 2\n\n1. first\n2. [x] done\n   - nested\n"
    );
    assert_eq!(
        contents(&store, "list"),
        ["one", "2", "first", "done", "nested"]
    );

    let (out, _) = write_back(
        md,
        "UPDATE blocks SET content = 'finished' WHERE block_type = 'list' AND content = 'done'",
    );
    assert!(out.contains("\n2. [x] finished\n"), "{out}");
    let (out, _) = write_back(
        md,
        "UPDATE blocks SET content = 'inner' WHERE block_type = 'list' AND content = 'nested'",
    );
    assert!(out.contains("\n   - inner\n"), "{out}");
}

#[test]
fn write_back_update_list_item_with_continuation_lines_and_unicode() {
    let (out, store) = write_back(
        "- two with `code`\n  continued\n- next\n",
        "UPDATE blocks SET content = 'short' WHERE content LIKE 'two%'",
    );
    assert_eq!(out, "- short\n- next\n");
    assert_eq!(contents(&store, "list"), ["short", "next"]);

    // Japanese and an emoji before the end of the item's text.
    let (out, _) = write_back(
        "- a😀b\n- 日本語です\n",
        "UPDATE blocks SET content = 'X' WHERE block_type = 'list'",
    );
    assert_eq!(out, "- X\n- X\n");
}

#[test]
fn write_back_list_rejects_multi_line_content() {
    let (err, file) = write_back_err(
        "- a\n",
        "UPDATE blocks SET content = 'x\ny' WHERE block_type = 'list'",
    );
    assert!(err.contains("single line"), "{err}");
    assert_eq!(file, "- a\n");
    let (err, _) = write_back_err(
        "# T\n",
        "INSERT INTO blocks (document_id, block_type, content) VALUES (0, 'list', 'x\ny')",
    );
    assert!(err.contains("single line"), "{err}");
}

#[test]
fn write_back_delete_list_items_without_disturbing_the_rest() {
    let md = "para\n\n- a\n- b\n- c\n\nafter\n";
    let (out, _) = write_back(md, "DELETE FROM blocks WHERE content = 'b'");
    assert_eq!(out, "para\n\n- a\n- c\n\nafter\n");
    let (out, _) = write_back(md, "DELETE FROM blocks WHERE content = 'a'");
    assert_eq!(out, "para\n\n- b\n- c\n\nafter\n");
    let (out, _) = write_back(md, "DELETE FROM blocks WHERE content = 'c'");
    assert_eq!(out, "para\n\n- a\n- b\n\nafter\n");
    let (out, store) = write_back(md, "DELETE FROM blocks WHERE block_type = 'list'");
    assert_eq!(out, "para\n\nafter\n");
    assert!(contents(&store, "list").is_empty());
}

#[test]
fn write_back_delete_list_item_with_nested_items_needs_them_too() {
    let md = "- a\n  - a1\n  - a2\n- b\n";
    let (err, file) = write_back_err(md, "DELETE FROM blocks WHERE content = 'a'");
    assert!(err.contains("nested items"), "{err}");
    assert_eq!(
        file, md,
        "nothing is written when the statement is rejected"
    );

    let (out, _) = write_back(md, "DELETE FROM blocks WHERE content IN ('a', 'a1', 'a2')");
    assert_eq!(out, "- b\n");
    // A nested item alone is fine.
    let (out, _) = write_back(md, "DELETE FROM blocks WHERE content = 'a1'");
    assert_eq!(out, "- a\n  - a2\n- b\n");
}

#[test]
fn write_back_delete_block_followed_directly_by_text_keeps_paragraphs_apart() {
    let (out, _) = write_back(
        "para\n\n# H\ntext\n",
        "DELETE FROM blocks WHERE block_type = 'heading'",
    );
    assert_eq!(out, "para\n\ntext\n");
}

#[test]
fn write_back_insert_list_item_after_an_item() {
    let md = "# T\n\n- one\n- two\n\nTail\n";
    // after_pre of "one"
    let pre: u32 = {
        let mut s = DocumentStore::new();
        s.add_str(md).unwrap();
        s.documents()[0]
            .blocks
            .iter()
            .find(|b| b.content == "one")
            .unwrap()
            .pre
    };
    let (out, store) = write_back(
        md,
        &format!(
            "INSERT INTO blocks (document_id, block_type, content, after_pre) \
             VALUES (0, 'list', 'new', {pre})"
        ),
    );
    assert_eq!(out, "# T\n\n- one\n- new\n- two\n\nTail\n");
    assert_eq!(contents(&store, "list"), ["one", "new", "two"]);
}

#[test]
fn write_back_insert_list_item_goes_after_nested_items_and_copies_the_marker() {
    let md = "1. [x] first\n   - child\n2. second\n";
    let pre = |text: &str| -> u32 {
        let mut s = DocumentStore::new();
        s.add_str(md).unwrap();
        s.documents()[0]
            .blocks
            .iter()
            .find(|b| b.content == text)
            .unwrap()
            .pre
    };
    // After the checked, ordered parent: past its child, unchecked, same marker.
    let (out, _) = write_back(
        md,
        &format!(
            "INSERT INTO blocks (document_id, block_type, content, after_pre) \
             VALUES (0, 'list', 'mid', {})",
            pre("first")
        ),
    );
    assert_eq!(out, "1. [x] first\n   - child\n1. mid\n2. second\n");
    // After the nested child: keeps the child's indent.
    let (out, _) = write_back(
        md,
        &format!(
            "INSERT INTO blocks (document_id, block_type, content, after_pre) \
             VALUES (0, 'list', 'sibling', {})",
            pre("child")
        ),
    );
    assert_eq!(out, "1. [x] first\n   - child\n   - sibling\n2. second\n");
}

#[test]
fn write_back_insert_list_item_in_order_and_as_a_new_list() {
    let md = "# T\n\n- a\n- b\n";
    let pre_a: u32 = {
        let mut s = DocumentStore::new();
        s.add_str(md).unwrap();
        s.documents()[0]
            .blocks
            .iter()
            .find(|b| b.content == "a")
            .unwrap()
            .pre
    };
    // Several rows after the same item keep their VALUES order.
    let (out, _) = write_back(
        md,
        &format!(
            "INSERT INTO blocks (document_id, block_type, content, after_pre) \
             VALUES (0, 'list', 'x', {pre_a}), (0, 'list', 'y', {pre_a})"
        ),
    );
    assert_eq!(out, "# T\n\n- a\n- x\n- y\n- b\n");
    // No list item to follow: a new bullet list, set off by a blank line.
    let (out, _) = write_back(
        "# T\n\ntext\n",
        "INSERT INTO blocks (document_id, block_type, content) VALUES (0, 'list', 'first')",
    );
    assert_eq!(out, "# T\n\ntext\n\n- first\n");
}

const TABLE_MD: &str = "# T\n\n| a | b |\n|---|:-:|\n| 1 \\| x |   2|\n| 3 | 4 |\n\nTail\n";

#[test]
fn write_back_update_table_cell_changes_only_that_cell() {
    let (out, store) = write_back(
        TABLE_MD,
        "UPDATE blocks SET content = 'B' WHERE block_type = 'table_cell' AND content = 'b'",
    );
    assert_eq!(
        out,
        "# T\n\n| a | B |\n|---|:-:|\n| 1 \\| x |   2|\n| 3 | 4 |\n\nTail\n"
    );
    assert_eq!(
        contents(&store, "table_cell"),
        ["a", "B", "1 | x", "2", "3", "4"]
    );

    // A body cell whose neighbour has an escaped pipe and odd spacing.
    let (out, _) = write_back(
        TABLE_MD,
        "UPDATE blocks SET content = 'two' WHERE block_type = 'table_cell' AND content = '2'",
    );
    assert!(out.contains("| 1 \\| x | two |\n"), "{out}");
}

#[test]
fn write_back_update_several_cells_of_one_row() {
    let (out, store) = write_back(
        TABLE_MD,
        "UPDATE blocks SET content = 'z' WHERE block_type = 'table_cell' AND content IN ('3', '4')",
    );
    assert!(out.contains("\n| z | z |\n"), "{out}");
    assert_eq!(
        contents(&store, "table_cell"),
        ["a", "b", "1 | x", "2", "z", "z"]
    );
}

#[test]
fn write_back_update_table_cell_escapes_pipes_and_rejects_line_breaks() {
    let (out, store) = write_back(
        TABLE_MD,
        "UPDATE blocks SET content = 'p|q' WHERE block_type = 'table_cell' AND content = '3'",
    );
    assert!(out.contains("| p\\|q | 4 |"), "{out}");
    assert_eq!(
        contents(&store, "table_cell")[4],
        "p|q",
        "the escaped pipe reads back as the text that was written"
    );

    let (err, file) = write_back_err(
        TABLE_MD,
        "UPDATE blocks SET content = 'a\nb' WHERE block_type = 'table_cell' AND content = '3'",
    );
    assert!(err.contains("line break"), "{err}");
    assert_eq!(file, TABLE_MD);
}

#[test]
fn write_back_cannot_delete_or_insert_table_cells() {
    let (err, file) = write_back_err(
        TABLE_MD,
        "DELETE FROM blocks WHERE block_type = 'table_cell' AND content = '3'",
    );
    assert!(err.contains("table cell"), "{err}");
    assert_eq!(file, TABLE_MD);
    let (err, _) = write_back_err(
        TABLE_MD,
        "DELETE FROM blocks WHERE block_type = 'table_align'",
    );
    assert!(err.contains("table cell"), "{err}");
    let (err, _) = write_back_err(
        TABLE_MD,
        "INSERT INTO blocks (document_id, block_type, content) VALUES (0, 'table_cell', 'x')",
    );
    assert!(err.contains("only supported for"), "{err}");
}

/// Updating any one list item or table cell changes that block's content to
/// the new text and nothing else: the block count and every other block's
/// content stay as they were. Covers nesting, ordered/checked items, wrapped
/// items, Japanese and emoji text, escaped pipes and uneven table spacing.
#[test]
fn write_back_update_of_any_single_list_item_or_cell_is_isolated() {
    let md = "# Title\n\nintro 😀 text\n\n- one\n- two with `code`\n  wrapped line\n  - nested 日本語\n    - deeper 😀x\n- [ ] todo\n- [x] done\n\n1. first\n2. second\n   - child\n10. tenth\n\n| a | b | c |\n|---|:-:|--:|\n| 1 \\| x |   2| `p` |\n|  日本 | 😀 | z |\n| 3 | 4 | 5 |\n\n- other list\n\nTail paragraph\n";
    let mut baseline = DocumentStore::new();
    baseline.add_str(md).unwrap();
    let blocks: Vec<(u32, String, String)> = baseline.documents()[0]
        .blocks
        .iter()
        .map(|b| (b.pre, b.block_type.as_str().to_string(), b.content.clone()))
        .collect();
    let targets: Vec<&(u32, String, String)> = blocks
        .iter()
        .filter(|(_, t, _)| t == "list" || t == "table_cell")
        .collect();
    assert!(
        targets.len() >= 20,
        "the document should have plenty to edit"
    );

    for (pre, block_type, original) in targets {
        let dir = tempfile::tempdir().unwrap();
        let path = write_md(&dir, "doc.md", md);
        let mut store = DocumentStore::new();
        store.add_file(&path).unwrap();
        store
            .execute_sql_mut(&format!(
                "UPDATE blocks SET content = 'NEW' WHERE pre = {pre}"
            ))
            .unwrap_or_else(|e| panic!("{block_type} {original:?}: {e}"));

        let after: Vec<(String, String)> = store.documents()[0]
            .blocks
            .iter()
            .map(|b| (b.block_type.as_str().to_string(), b.content.clone()))
            .collect();
        assert_eq!(
            after.len(),
            blocks.len(),
            "{block_type} {original:?}: block count changed\n{}",
            std::fs::read_to_string(&path).unwrap()
        );
        for (i, ((_, t, before), (t_after, c_after))) in blocks.iter().zip(&after).enumerate() {
            assert_eq!(
                t, t_after,
                "{block_type} {original:?}: block {i} changed type"
            );
            let expected = if blocks[i].0 == *pre {
                "NEW"
            } else {
                before.as_str()
            };
            assert_eq!(
                c_after,
                expected,
                "{block_type} {original:?}: block {i} is wrong\n{}",
                std::fs::read_to_string(&path).unwrap()
            );
        }
    }
}

/// Deleting any one block (that can be deleted on its own) removes exactly
/// that block: every other block keeps its type and content, so removing
/// lines never glues a paragraph to a list or two lists together.
#[test]
fn write_back_delete_of_any_single_block_removes_only_that_block() {
    let md = "---\ntitle: x\n---\n\n# Title\ntext right under the heading\n\nintro\n\n- one\n- two\n  - nested\n- three\n\n1. first\n2. second\n\n```rust\nfn f() {}\n```\n\n> quoted\n\nplain paragraph\n## Sub\n\n- last list\n\nTail\n";
    let mut baseline = DocumentStore::new();
    baseline.add_str(md).unwrap();
    let blocks: Vec<(u32, String, String)> = baseline.documents()[0]
        .blocks
        .iter()
        .map(|b| (b.pre, b.block_type.as_str().to_string(), b.content.clone()))
        .collect();

    let mut deleted = 0;
    for (i, (pre, block_type, content)) in blocks.iter().enumerate() {
        // A nested parent is only deletable together with its children.
        let has_children = baseline.documents()[0]
            .blocks
            .get(i + 1)
            .zip(baseline.documents()[0].blocks.get(i))
            .is_some_and(|(next, this)| {
                this.block_type.as_str() == "list"
                    && next.block_type.as_str() == "list"
                    && next.properties.get("level").and_then(|v| v.as_int())
                        > this.properties.get("level").and_then(|v| v.as_int())
            });
        if has_children {
            continue;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = write_md(&dir, "doc.md", md);
        let mut store = DocumentStore::new();
        store.add_file(&path).unwrap();
        store
            .execute_sql_mut(&format!("DELETE FROM blocks WHERE pre = {pre}"))
            .unwrap_or_else(|e| panic!("{block_type} {content:?}: {e}"));
        deleted += 1;

        let after: Vec<(String, String)> = store.documents()[0]
            .blocks
            .iter()
            .map(|b| (b.block_type.as_str().to_string(), b.content.clone()))
            .collect();
        let expected: Vec<(String, String)> = blocks
            .iter()
            .enumerate()
            .filter(|(j, _)| j != &i)
            .map(|(_, (_, t, c))| (t.clone(), c.clone()))
            .collect();
        assert_eq!(
            after,
            expected,
            "deleting {block_type} {content:?} changed something else\n{}",
            std::fs::read_to_string(&path).unwrap()
        );
    }
    assert!(deleted >= 12, "only {deleted} blocks were exercised");
}

#[test]
fn write_back_refuses_a_file_edited_since_it_was_indexed() {
    let md = "# Title\n\nfirst\n\nsecond\n\n- item\n";
    for sql in [
        "UPDATE blocks SET content = 'x' WHERE content = 'first'",
        "DELETE FROM blocks WHERE content = 'first'",
        "INSERT INTO blocks (document_id, block_type, content) VALUES (0, 'paragraph', 'new')",
        "UPDATE blocks SET content = 'x' WHERE content = 'item'",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = write_md(&dir, "doc.md", md);
        let mut store = DocumentStore::new();
        store.add_file(&path).unwrap();
        // The file gains a line above everything after it was indexed.
        let edited = format!("added above\n\n{md}");
        std::fs::write(&path, &edited).unwrap();
        let err = store.execute_sql_mut(sql).unwrap_err().to_string();
        assert!(err.contains("changed since it was indexed"), "{sql}: {err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), edited, "{sql}");
    }
}

#[test]
fn write_back_works_on_a_store_read_back_from_its_file() {
    let dir = tempfile::tempdir().unwrap();
    let md_path = write_md(
        &dir,
        "doc.md",
        "# T\n\nfirst\n\n- a\n\n| x | y |\n|---|---|\n| 1 | 2 |\n",
    );
    let db = dir.path().join("s.mq-db");
    let mut base = DocumentStore::new();
    base.add_file(&md_path).unwrap();
    base.save(&db).unwrap();

    // Like the CLI: open lazily, load everything, then write back. The blocks
    // decoded from the file must compare equal to a fresh parse.
    let mut store = DocumentStore::open(&db).unwrap();
    store.load_all_blocks().unwrap();
    store.load_all_indexes().unwrap();
    for sql in [
        "UPDATE blocks SET content = 'one' WHERE content = 'first'",
        "UPDATE blocks SET content = 'b' WHERE content = 'a'",
        "UPDATE blocks SET content = '9' WHERE content = '2'",
    ] {
        store.execute_sql_mut(sql).unwrap();
    }
    assert_eq!(
        std::fs::read_to_string(&md_path).unwrap(),
        "# T\n\none\n\n- b\n\n| x | y |\n|---|---|\n| 1 | 9 |\n"
    );
}

#[test]
fn write_back_keeps_crlf_line_endings() {
    let md =
        "# Title\r\n\r\nfirst\r\n\r\n- a\r\n- b\r\n\r\n| x | y |\r\n|---|---|\r\n| 1 | 2 |\r\n";
    let (out, _) = write_back(
        md,
        "UPDATE blocks SET content = 'edited' WHERE content = 'first'",
    );
    assert_eq!(out, md.replace("first", "edited"));
    let (out, _) = write_back(md, "DELETE FROM blocks WHERE content = 'a'");
    assert_eq!(out, md.replace("- a\r\n", ""));
    let (out, _) = write_back(md, "UPDATE blocks SET content = '9' WHERE content = '2'");
    assert_eq!(out, md.replace("| 2 |", "| 9 |"));
    // A multi-line replacement (a code block) uses CRLF too.
    let (out, _) = write_back(
        md,
        "INSERT INTO blocks (document_id, block_type, content, lang) VALUES (0, 'code', 'let x = 1;\nlet y = 2;', 'rust')",
    );
    assert!(
        out.ends_with("```rust\r\nlet x = 1;\r\nlet y = 2;\r\n```\r\n"),
        "{out:?}"
    );
    assert!(
        !out.replace("\r\n", "").contains('\n'),
        "no bare line feeds: {out:?}"
    );
}

#[test]
fn write_back_refuses_mixed_line_endings_and_leaves_the_file_alone() {
    let md = "# Title\r\n\r\nfirst\n\nsecond\r\n";
    let (err, file) = write_back_err(
        md,
        "UPDATE blocks SET content = 'x' WHERE content = 'first'",
    );
    assert!(err.contains("mixes"), "{err}");
    assert_eq!(file, md);
}

#[test]
fn write_back_preserves_a_missing_final_newline_and_a_lone_blank_line() {
    let (out, _) = write_back(
        "# T\n\nbody",
        "UPDATE blocks SET content = 'x' WHERE content = 'body'",
    );
    assert_eq!(out, "# T\n\nx");
    let (out, _) = write_back(
        "# T\n\nbody\n\n\n",
        "UPDATE blocks SET content = 'x' WHERE content = 'body'",
    );
    assert_eq!(out, "# T\n\nx\n\n\n");
}

#[test]
fn write_back_statements_can_follow_one_another() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "doc.md", "# T\n\none\n\ntwo\n");
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();
    store
        .execute_sql_mut("UPDATE blocks SET content = '1' WHERE content = 'one'")
        .unwrap();
    store
        .execute_sql_mut("DELETE FROM blocks WHERE content = 'two'")
        .unwrap();
    store
        .execute_sql_mut(
            "INSERT INTO blocks (document_id, block_type, content) VALUES (0, 'paragraph', 'three')",
        )
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "# T\n\n1\n\nthree\n"
    );
}

#[cfg(unix)]
#[test]
fn write_back_over_several_files_is_all_or_nothing() {
    use std::os::unix::fs::PermissionsExt;
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let a = write_md(&dir_a, "a.md", "# A\n\nshared\n");
    let b = write_md(&dir_b, "b.md", "# B\n\nshared\n");
    let mut store = DocumentStore::new();
    store.add_file(&a).unwrap();
    store.add_file(&b).unwrap();

    // The second file's directory refuses new files, so replacing it fails.
    std::fs::set_permissions(dir_b.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
    let result =
        store.execute_sql_mut("UPDATE blocks SET content = 'changed' WHERE content = 'shared'");
    std::fs::set_permissions(dir_b.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    if result.is_ok() {
        return; // running as root: directory permissions do not apply
    }
    assert_eq!(
        std::fs::read_to_string(&a).unwrap(),
        "# A\n\nshared\n",
        "rolled back"
    );
    assert_eq!(std::fs::read_to_string(&b).unwrap(), "# B\n\nshared\n");
    // The store still agrees with the files.
    let still = store
        .execute_sql_mut("SELECT count(*) FROM blocks WHERE content = 'shared'")
        .unwrap();
    assert_eq!(still.text_rows()[0][0], "2");
}

#[rstest]
#[case::same_path_twice(false)]
#[cfg_attr(unix, case::symlink_alias(true))]
fn write_back_refuses_two_documents_sharing_one_file(#[case] via_symlink: bool) {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(&dir, "a.md", "# A\n\nBody\n");
    let second = if via_symlink {
        #[cfg(unix)]
        {
            let link = dir.path().join("link.md");
            std::os::unix::fs::symlink(&path, &link).unwrap();
            link
        }
        #[cfg(not(unix))]
        unreachable!()
    } else {
        path.clone()
    };
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();
    store.add_file(&second).unwrap();

    let err = store
        .execute_sql_mut(
            "INSERT INTO blocks (document_id, block_type, content) VALUES \
             (0, 'paragraph', 'A'), (1, 'paragraph', 'B')",
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("share the source file"), "{err}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "# A\n\nBody\n");
}

#[test]
fn write_back_failure_on_second_file_restores_first_file_and_store() {
    let dir = tempfile::tempdir().unwrap();
    let path_a = write_md(&dir, "a.md", "# A\n\nBodyA\n");
    let path_b = write_md(&dir, "b.md", "# B\n\nBodyB\n");
    let mut store = DocumentStore::new();
    store.add_file(&path_a).unwrap();
    store.add_file(&path_b).unwrap();
    // The second document's file disappears after indexing.
    std::fs::remove_file(&path_b).unwrap();

    let res = store.execute_sql_mut(
        "INSERT INTO blocks (document_id, block_type, content) VALUES \
         (0, 'paragraph', 'ExtraA'), (1, 'paragraph', 'ExtraB')",
    );
    assert!(res.is_err());
    assert_eq!(std::fs::read_to_string(&path_a).unwrap(), "# A\n\nBodyA\n");
    let out = store
        .execute_sql_mut("SELECT count(*) FROM blocks WHERE content = 'ExtraA'")
        .unwrap();
    assert_eq!(out.text_rows()[0][0], "0");
}

#[cfg(unix)]
#[test]
fn write_back_in_an_unreadable_directory_fails_without_changing_the_file() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("sub");
    std::fs::create_dir(&sub).unwrap();
    let path = sub.join("a.md");
    std::fs::write(&path, "# A\n\nBody\n").unwrap();
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o300)).unwrap();
    let res = store.execute_sql_mut("UPDATE blocks SET content = 'New' WHERE content = 'Body'");
    std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o700)).unwrap();
    if res.is_ok() {
        return; // root ignores directory modes
    }
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "# A\n\nBody\n");
}

mod write_back_props {
    use crate::DocumentStore;
    use proptest::prelude::*;

    /// A document of distinct paragraphs, headings and list items.
    fn arb_doc() -> impl Strategy<Value = Vec<String>> {
        prop::collection::vec(0u8..3, 1..8).prop_map(|kinds| {
            kinds
                .iter()
                .enumerate()
                .map(|(i, k)| match k {
                    0 => format!("para{i}x"),
                    1 => format!("# head{i}x"),
                    _ => format!("- item{i}x"),
                })
                .collect()
        })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        /// Updating one block rewrites exactly that block's text in the file,
        /// whatever the line endings or trailing newline, and the file stays
        /// in sync with the store (a second edit still works).
        #[test]
        fn update_touches_only_the_matched_block(
            blocks in arb_doc(),
            pick in any::<prop::sample::Index>(),
            crlf in any::<bool>(),
            trailing in any::<bool>(),
        ) {
            let eol = if crlf { "\r\n" } else { "\n" };
            let sep = format!("{eol}{eol}");
            let mut text = blocks.join(&sep);
            if trailing { text.push_str(eol); }
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("a.md");
            std::fs::write(&path, &text).unwrap();
            let mut store = DocumentStore::new();
            store.add_file(&path).unwrap();

            let i = pick.index(blocks.len());
            let target = &blocks[i];
            let visible = target.trim_start_matches(['#', '-', ' ']);
            let (prefix, _) = target.split_at(target.len() - visible.len());
            let sql = format!("UPDATE blocks SET content = 'NEW' WHERE content = '{visible}'");
            let out = store.execute_sql_mut(&sql).unwrap();
            prop_assert_eq!(&out.text_rows()[0][0], "1");

            let mut expected = blocks.clone();
            expected[i] = format!("{prefix}NEW");
            let mut want = expected.join(&sep);
            if trailing { want.push_str(eol); }
            prop_assert_eq!(std::fs::read_to_string(&path).unwrap(), want);

            let again = store
                .execute_sql_mut("UPDATE blocks SET content = 'NEWER' WHERE content = 'NEW'")
                .unwrap();
            prop_assert_eq!(&again.text_rows()[0][0], "1");
        }

        /// Several blocks of one document updated in a single statement.
        #[test]
        fn multi_block_update_rewrites_each_matched_block(
            blocks in arb_doc(),
            mask in prop::collection::vec(any::<bool>(), 8),
            crlf in any::<bool>(),
        ) {
            let eol = if crlf { "\r\n" } else { "\n" };
            let sep = format!("{eol}{eol}");
            let text = blocks.join(&sep) + eol;
            let chosen: Vec<usize> = (0..blocks.len()).filter(|i| mask[*i]).collect();
            prop_assume!(!chosen.is_empty());
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("a.md");
            std::fs::write(&path, &text).unwrap();
            let mut store = DocumentStore::new();
            store.add_file(&path).unwrap();

            let mut expected = blocks.clone();
            let mut visibles = Vec::new();
            for &i in &chosen {
                let visible = blocks[i].trim_start_matches(['#', '-', ' ']).to_string();
                let prefix = &blocks[i][..blocks[i].len() - visible.len()];
                expected[i] = format!("{prefix}NEW");
                visibles.push(format!("'{visible}'"));
            }
            let sql = format!(
                "UPDATE blocks SET content = 'NEW' WHERE content IN ({})",
                visibles.join(", ")
            );
            let out = store.execute_sql_mut(&sql).unwrap();
            prop_assert_eq!(out.text_rows()[0][0].clone(), chosen.len().to_string());
            prop_assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                expected.join(&sep) + eol
            );
        }

        /// Deleting a paragraph leaves the other blocks as they were.
        #[test]
        fn delete_removes_only_the_paragraph(
            blocks in arb_doc(),
            pick in any::<prop::sample::Index>(),
            crlf in any::<bool>(),
            trailing in any::<bool>(),
        ) {
            let i = pick.index(blocks.len());
            prop_assume!(blocks[i].starts_with("para"));
            let eol = if crlf { "\r\n" } else { "\n" };
            let sep = format!("{eol}{eol}");
            let mut text = blocks.join(&sep);
            if trailing { text.push_str(eol); }
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("a.md");
            std::fs::write(&path, &text).unwrap();
            let mut store = DocumentStore::new();
            store.add_file(&path).unwrap();

            let sql = format!("DELETE FROM blocks WHERE content = '{}'", blocks[i]);
            store.execute_sql_mut(&sql).unwrap();

            let rest: Vec<&String> = blocks.iter().enumerate().filter(|(j, _)| *j != i).map(|(_, b)| b).collect();
            let mut want = rest.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(&sep);
            if trailing && !rest.is_empty() { want.push_str(eol); }
            prop_assert_eq!(std::fs::read_to_string(&path).unwrap(), want);
        }

        /// A paragraph inserted without an anchor lands at the end.
        #[test]
        fn insert_appends_a_paragraph(
            blocks in arb_doc(),
            crlf in any::<bool>(),
            trailing in any::<bool>(),
        ) {
            // A one-line file with no line break has no line ending to keep.
            prop_assume!(!(crlf && !trailing && blocks.len() == 1));
            let eol = if crlf { "\r\n" } else { "\n" };
            let sep = format!("{eol}{eol}");
            let mut text = blocks.join(&sep);
            if trailing { text.push_str(eol); }
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("a.md");
            std::fs::write(&path, &text).unwrap();
            let mut store = DocumentStore::new();
            store.add_file(&path).unwrap();

            store
                .execute_sql_mut(
                    "INSERT INTO blocks (document_id, block_type, content) VALUES (0, 'paragraph', 'inserted')",
                )
                .unwrap();
            let mut want = format!("{}{sep}inserted", blocks.join(&sep));
            if trailing { want.push_str(eol); }
            prop_assert_eq!(std::fs::read_to_string(&path).unwrap(), want);
        }

        /// A file edited behind the store's back is never written over.
        #[test]
        fn stale_files_are_refused(blocks in arb_doc(), extra in "[a-z]{1,6}") {
            let text = blocks.join("\n\n") + "\n";
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("a.md");
            std::fs::write(&path, &text).unwrap();
            let mut store = DocumentStore::new();
            store.add_file(&path).unwrap();
            let changed = format!("{extra}zz\n\n{text}");
            std::fs::write(&path, &changed).unwrap();
            let visible = blocks[0].trim_start_matches(['#', '-', ' ']).to_string();
            let sql = format!("UPDATE blocks SET content = 'NEW' WHERE content = '{visible}'");
            prop_assert!(store.execute_sql_mut(&sql).is_err());
            prop_assert_eq!(std::fs::read_to_string(&path).unwrap(), changed);
        }
    }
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

fn on_disk_tables(path: &std::path::Path) -> Vec<String> {
    let store = DocumentStore::load(path).unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("SHOW TABLES")
        .unwrap()
        .text_rows()
        .into_iter()
        .map(|r| r[0].clone())
        .collect()
}

fn on_disk_count(path: &std::path::Path, table: &str) -> String {
    let store = DocumentStore::load(path).unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute(&format!("SELECT count(*) FROM {table}"))
        .unwrap()
        .text_rows()[0][0]
        .clone()
}

fn empty_store_file() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.mq-db");
    DocumentStore::new().save(&path).unwrap();
    (dir, path)
}

#[test]
fn uncommitted_transaction_never_reaches_the_file() {
    let (_dir, path) = empty_store_file();
    let store = DocumentStore::open(&path).unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("BEGIN").unwrap();
    engine.execute("CREATE TABLE t (x INT)").unwrap();
    engine.execute("INSERT INTO t VALUES (1)").unwrap();
    assert!(!on_disk_tables(&path).contains(&"t".to_string()));
    // Exit without COMMIT.
    drop(engine);
    drop(store);
    assert!(!on_disk_tables(&path).contains(&"t".to_string()));
}

#[test]
fn committed_transaction_is_published_at_commit() {
    let (_dir, path) = empty_store_file();
    let store = DocumentStore::open(&path).unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("BEGIN").unwrap();
    engine.execute("CREATE TABLE t (x INT)").unwrap();
    engine.execute("INSERT INTO t VALUES (1)").unwrap();
    engine.execute("INSERT INTO t VALUES (2)").unwrap();
    engine.execute("UPDATE t SET x = 3 WHERE x = 1").unwrap();
    engine.execute("COMMIT").unwrap();
    assert_eq!(on_disk_count(&path, "t"), "2");
    drop(engine);
    drop(store);
    let reopened = DocumentStore::open(&path).unwrap();
    let out = SqlEngine::new(&reopened)
        .unwrap()
        .execute("SELECT x FROM t ORDER BY x")
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![vec!["2".to_string()], vec!["3".to_string()]]
    );
}

#[test]
fn rollback_leaves_file_unchanged_and_later_commits_still_land() {
    let (_dir, path) = empty_store_file();
    let store = DocumentStore::open(&path).unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE TABLE t (x INT)").unwrap();
    engine.execute("INSERT INTO t VALUES (1)").unwrap();
    engine.execute("BEGIN").unwrap();
    engine.execute("INSERT INTO t VALUES (2)").unwrap();
    engine.execute("DELETE FROM t WHERE x = 1").unwrap();
    engine.execute("CREATE TABLE u (y INT)").unwrap();
    engine.execute("ROLLBACK").unwrap();
    assert_eq!(on_disk_count(&path, "t"), "1");
    assert!(!on_disk_tables(&path).contains(&"u".to_string()));

    engine.execute("INSERT INTO t VALUES (5)").unwrap();
    drop(engine);
    drop(store);
    let reopened = DocumentStore::open(&path).unwrap();
    let out = SqlEngine::new(&reopened)
        .unwrap()
        .execute("SELECT x FROM t ORDER BY x")
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![vec!["1".to_string()], vec!["5".to_string()]]
    );
}

#[test]
fn another_sessions_commit_is_durable_while_a_transaction_is_open() {
    let (_dir, path) = empty_store_file();
    let store = DocumentStore::open(&path).unwrap();
    let engine_a = SqlEngine::new(&store).unwrap();
    let engine_b = SqlEngine::new(&store).unwrap();
    engine_a.execute("BEGIN").unwrap();
    engine_b.execute("CREATE TABLE audit (id TEXT)").unwrap();
    assert!(on_disk_tables(&path).contains(&"audit".to_string()));
    engine_a.execute("ROLLBACK").unwrap_err();
}

#[test]
fn write_back_transaction_without_commit_leaves_store_file_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let md = write_md(&dir, "doc.md", "# Old Title\n\nBody text\n");
    let path = dir.path().join("store.mq-db");
    let mut store = DocumentStore::new();
    store.add_file(&md).unwrap();
    store.save(&path).unwrap();
    drop(store);

    let mut store = DocumentStore::open(&path).unwrap();
    store.load_all_blocks().unwrap();
    store.execute_sql_mut("BEGIN").unwrap();
    let out = store
        .execute_sql_mut("UPDATE blocks SET content = 'New Title' WHERE block_type = 'heading'")
        .unwrap();
    assert_eq!(out.text_rows()[0][0], "1");
    drop(store);

    let mut reopened = DocumentStore::load(&path).unwrap();
    reopened.load_all_blocks().unwrap();
    assert!(
        reopened.documents()[0]
            .blocks
            .iter()
            .any(|b| b.content == "Old Title")
    );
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
fn json_output_uses_value_types_not_text_shape() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT '007' AS code, 7 AS n, NULL AS z, 'true' AS t")
        .unwrap();
    assert_eq!(
        out.to_json(),
        "[{\"code\":\"007\",\"n\":7,\"z\":null,\"t\":\"true\"}]\n"
    );
    assert_eq!(
        out.to_json_value(),
        serde_json::json!([{"code": "007", "n": 7, "z": null, "t": "true"}])
    );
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
fn read_markdown_queries_files_without_an_index() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("sub")).unwrap();
    std::fs::write(dir.path().join("a.md"), "# Alpha\n\nfirst\n").unwrap();
    std::fs::write(
        dir.path().join("sub/b.md"),
        "# Beta\n\n```rust\nfn x() {}\n```\n",
    )
    .unwrap();
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let pattern = format!("{}/**/*.md", dir.path().display());

    let out = engine
        .execute(&format!(
            "SELECT m.content, m.depth FROM read_markdown('{pattern}') m \
             WHERE m.block_type = 'heading' ORDER BY m.content"
        ))
        .unwrap();
    assert_eq!(
        out.rows,
        vec![
            vec![Value::str("Alpha"), Value::Int(1)],
            vec![Value::str("Beta"), Value::Int(1)]
        ]
    );

    let out = engine
        .execute(&format!(
            "SELECT path FROM read_markdown('{pattern}') WHERE lang = 'rust'"
        ))
        .unwrap();
    assert!(out.text_rows()[0][0].ends_with("b.md"), "{:?}", out.rows);
}

#[test]
fn read_markdown_reparses_only_when_files_change() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.md");
    std::fs::write(&file, "# Alpha\n").unwrap();
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let sql = format!(
        "SELECT content FROM read_markdown('{}/*.md') WHERE block_type = 'heading'",
        dir.path().display()
    );
    assert_eq!(engine.execute(&sql).unwrap().text_rows()[0][0], "Alpha");
    assert_eq!(engine.execute(&sql).unwrap().text_rows()[0][0], "Alpha");
    std::fs::write(&file, "# Beta changed\n").unwrap();
    assert_eq!(
        engine.execute(&sql).unwrap().text_rows()[0][0],
        "Beta changed"
    );
}

#[test]
fn read_markdown_detects_same_size_edit_with_unchanged_mtime() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.md");
    std::fs::write(&file, "# Alpha\n").unwrap();
    let mtime = std::fs::metadata(&file).unwrap().modified().unwrap();
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let sql = format!(
        "SELECT content FROM read_markdown('{}/*.md')",
        dir.path().display()
    );
    assert_eq!(engine.execute(&sql).unwrap().text_rows()[0][0], "Alpha");

    std::fs::write(&file, "# Bravo\n").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(mtime)
        .unwrap();

    assert_eq!(engine.execute(&sql).unwrap().text_rows()[0][0], "Bravo");
}

#[cfg(unix)]
#[test]
fn read_markdown_does_not_serve_cache_after_read_access_is_revoked() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.md");
    std::fs::write(&file, "# Alpha\n").unwrap();
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let sql = format!("SELECT content FROM read_markdown('{}')", file.display());
    engine.execute(&sql).unwrap();

    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
    // Root reads regardless of the mode.
    if std::fs::File::open(&file).is_err() {
        assert!(engine.execute(&sql).is_err());
    }
}

/// Runs `sql` on mq-db and on SQLite and compares the rows, numbers by value.
fn assert_same_as_sqlite(sql: &str) {
    let store = DocumentStore::new();
    let ours = SqlEngine::new(&store)
        .unwrap()
        .execute(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    let mut stmt = conn.prepare(sql).unwrap();
    let ncols = stmt.column_count();
    let theirs: Vec<Vec<Value>> = stmt
        .query_map([], |row| {
            Ok((0..ncols)
                .map(|i| match row.get_ref(i).unwrap() {
                    rusqlite::types::ValueRef::Null => Value::Null,
                    rusqlite::types::ValueRef::Integer(n) => Value::Int(n),
                    rusqlite::types::ValueRef::Real(f) => Value::Float(f),
                    rusqlite::types::ValueRef::Text(t) => {
                        Value::str(std::str::from_utf8(t).unwrap())
                    }
                    rusqlite::types::ValueRef::Blob(_) => unreachable!(),
                })
                .collect())
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let same = |a: &Value, b: &Value| match (a.as_f64(), b.as_f64()) {
        (Some(x), Some(y)) => (x - y).abs() < 1e-9,
        _ => a == b,
    };
    assert!(
        ours.rows.len() == theirs.len()
            && ours
                .rows
                .iter()
                .zip(&theirs)
                .all(|(a, b)| a.len() == b.len() && a.iter().zip(b).all(|(x, y)| same(x, y))),
        "{sql}\nmq-db:  {:?}\nsqlite: {:?}",
        ours.rows,
        theirs
    );
}

const WINDOW_DATA: &str = "WITH t(g, x, k) AS (VALUES ('a', 1, 1), ('a', 2, 2), ('a', 2, 3), \
     ('b', 5, 4), ('b', NULL, 5), ('b', 7, 6), ('c', 3, 7))";

#[rstest]
#[case("row_number() OVER (PARTITION BY g ORDER BY k)")]
#[case("row_number() OVER (ORDER BY k DESC)")]
#[case("rank() OVER (PARTITION BY g ORDER BY x)")]
#[case("dense_rank() OVER (ORDER BY x)")]
#[case("percent_rank() OVER (PARTITION BY g ORDER BY x)")]
#[case("cume_dist() OVER (ORDER BY x)")]
#[case("ntile(3) OVER (ORDER BY k)")]
#[case("lag(x) OVER (PARTITION BY g ORDER BY k)")]
#[case("lead(x, 2, -1) OVER (ORDER BY k)")]
#[case("first_value(x) OVER (PARTITION BY g ORDER BY k DESC)")]
#[case("last_value(x) OVER (PARTITION BY g ORDER BY k)")]
#[case("nth_value(x, 2) OVER (PARTITION BY g ORDER BY k)")]
#[case("sum(x) OVER (PARTITION BY g)")]
#[case("sum(x) OVER (PARTITION BY g ORDER BY x)")]
#[case("count(*) OVER ()")]
#[case("count(x) OVER (ORDER BY k)")]
#[case("avg(x) OVER (ORDER BY k ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING)")]
#[case("min(x) OVER (ORDER BY k ROWS BETWEEN 2 PRECEDING AND CURRENT ROW)")]
#[case("max(x) OVER (PARTITION BY g ORDER BY k ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING)")]
#[case("sum(k) OVER (ORDER BY k ROWS BETWEEN 3 PRECEDING AND 2 PRECEDING)")]
fn window_functions_match_sqlite(#[case] call: &str) {
    assert_same_as_sqlite(&format!(
        "{WINDOW_DATA} SELECT g, x, k, {call} AS w FROM t ORDER BY k"
    ));
}

#[test]
fn qualify_named_windows_and_window_order_by() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(&format!(
            "{WINDOW_DATA} SELECT g, k, row_number() OVER w AS rn FROM t \
             WINDOW w AS (PARTITION BY g ORDER BY k DESC) QUALIFY rn = 1 ORDER BY g"
        ))
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![
            vec!["a", "3", "1"],
            vec!["b", "6", "1"],
            vec!["c", "7", "1"]
        ]
    );

    let out = engine
        .execute(&format!(
            "{WINDOW_DATA} SELECT * FROM t QUALIFY row_number() OVER (PARTITION BY g ORDER BY k) = 2"
        ))
        .unwrap();
    assert_eq!(
        out.columns,
        vec!["g", "x", "k"],
        "hidden window columns stay hidden"
    );
    assert_eq!(out.rows.len(), 2);

    let out = engine
        .execute(&format!(
            "{WINDOW_DATA} SELECT k FROM t ORDER BY lag(k) OVER (ORDER BY k) DESC NULLS LAST LIMIT 1"
        ))
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["7"]]);

    let err = engine
        .execute(&format!(
            "{WINDOW_DATA} SELECT g, count(*), rank() OVER () FROM t GROUP BY g"
        ))
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("window functions cannot be combined")
    );
}

#[test]
fn window_over_blocks_numbers_sections_per_document() {
    let mut store = DocumentStore::new();
    store.add_str("# A\n\n## A1\n\n## A2\n").unwrap();
    store.add_str("# B\n\n## B1\n").unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "SELECT content, row_number() OVER (PARTITION BY document_id ORDER BY pre) AS n \
             FROM blocks WHERE block_type = 'heading' AND depth = 2 ORDER BY content",
        )
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![vec!["A1", "1"], vec!["A2", "2"], vec!["B1", "1"]]
    );
}

#[test]
fn unnest_expands_json_arrays_laterally() {
    let mut store = DocumentStore::new();
    store
        .add_str_with_path("---\ntags: [rust, db]\n---\n# One\n", Some("one.md".into()))
        .unwrap();
    store
        .add_str_with_path("---\ntags: [db]\n---\n# Two\n", Some("two.md".into()))
        .unwrap();
    store
        .add_str_with_path("# Three\n", Some("three.md".into()))
        .unwrap();
    let engine = SqlEngine::new(&store).unwrap();

    let out = engine
        .execute(
            "SELECT t.tag, count(*) AS n FROM documents d, UNNEST(d.tags) AS t(tag) \
             GROUP BY t.tag ORDER BY n DESC, t.tag",
        )
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["db", "2"], vec!["rust", "1"]]);

    let out = engine
        .execute(
            "SELECT d.path, t.tag FROM documents d LEFT JOIN UNNEST(d.tags) AS t(tag) ON true \
             WHERE t.tag IS NULL",
        )
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["three.md", "NULL"]]);

    let out = engine
        .execute("SELECT u.v, u.n FROM UNNEST('[10, \"x\", null]') WITH ORDINALITY AS u(v, n)")
        .unwrap();
    assert_eq!(
        out.rows,
        vec![
            vec![Value::Int(10), Value::Int(1)],
            vec![Value::str("x"), Value::Int(2)],
            vec![Value::Null, Value::Int(3)],
        ]
    );
    assert!(engine.execute("SELECT * FROM UNNEST('nope')").is_err());
}

#[test]
fn copy_to_writes_files_in_the_requested_format() {
    let mut store = DocumentStore::new();
    store.add_str("# Title\n\nbody, with comma\n").unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let csv = dir.path().join("out.csv");
    let out = engine
        .execute(&format!(
            "COPY (SELECT block_type, content FROM blocks ORDER BY pre) TO '{}'",
            csv.display()
        ))
        .unwrap();
    assert_eq!(out.rows, vec![vec![Value::Int(2)]]);
    assert_eq!(
        std::fs::read_to_string(&csv).unwrap(),
        "block_type,content\nheading,Title\nparagraph,\"body, with comma\"\n"
    );

    let json = dir.path().join("out.data");
    engine
        .execute(&format!(
            "COPY (SELECT depth FROM blocks WHERE block_type = 'heading') TO '{}' (FORMAT ndjson)",
            json.display()
        ))
        .unwrap();
    assert_eq!(std::fs::read_to_string(&json).unwrap(), "{\"depth\":1}\n");

    assert!(
        crate::sql::ParsedStatement::parse(&format!("COPY blocks TO '{}'", csv.display()))
            .unwrap()
            .touches_files()
    );
    assert!(engine.execute("COPY blocks FROM 'x.csv'").is_err());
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
fn unnest_of_an_outer_column_inside_a_subquery_is_correlated() {
    let mut store = DocumentStore::new();
    store
        .add_str_with_path("---\ntags: [rust, db]\n---\n# One\n", Some("one.md".into()))
        .unwrap();
    store
        .add_str_with_path("---\ntags: [web]\n---\n# Two\n", Some("two.md".into()))
        .unwrap();
    let engine = SqlEngine::new(&store).unwrap();

    let out = engine
        .execute(
            "SELECT path FROM documents d WHERE EXISTS \
             (SELECT 1 FROM UNNEST(d.tags) AS t(tag) WHERE t.tag = 'db')",
        )
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["one.md"]]);

    let out = engine
        .execute(
            "SELECT path FROM documents d WHERE NOT EXISTS \
             (SELECT 1 FROM UNNEST(d.tags) AS t(tag) WHERE t.tag = 'db')",
        )
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["two.md"]]);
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

#[rstest]
#[case(
    "replace(content, '90 days', '30 days')",
    "Rotate every 30 days, see [Error codes](errors.md) for *details*."
)]
#[case(
    "replace(content, 'Error codes', 'Errors')",
    "Rotate every 90 days, see [Errors](errors.md) for *details*."
)]
#[case(
    "replace(content, 'details', 'more')",
    "Rotate every 90 days, see [Error codes](errors.md) for *more*."
)]
#[case(
    "content || ' Thanks.'",
    "Rotate every 90 days, see [Error codes](errors.md) for *details*. Thanks."
)]
fn write_back_update_keeps_inline_markup_in_a_paragraph(#[case] set: &str, #[case] expected: &str) {
    let dir = tempfile::tempdir().unwrap();
    let path = write_md(
        &dir,
        "doc.md",
        "# T\n\nRotate every 90 days, see [Error codes](errors.md) for *details*.\n",
    );
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    store
        .execute_sql_mut(&format!(
            "UPDATE blocks SET content = {set} WHERE block_type = 'paragraph'"
        ))
        .unwrap();

    let on_disk = std::fs::read_to_string(&path).unwrap();
    assert_eq!(on_disk, format!("# T\n\n{expected}\n"));
}

#[test]
fn write_back_refuses_a_paragraph_change_it_cannot_place() {
    let dir = tempfile::tempdir().unwrap();
    let source = "# T\n\nSee [docs](d.md) now.\n";
    let path = write_md(&dir, "doc.md", source);
    let mut store = DocumentStore::new();
    store.add_file(&path).unwrap();

    let err = store
        .execute_sql_mut(
            "UPDATE blocks SET content = 'Something else' WHERE block_type = 'paragraph'",
        )
        .unwrap_err();
    assert!(err.to_string().contains("DELETE it and INSERT"), "{err}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
}

#[test]
fn deny_files_blocks_every_path_to_the_filesystem() {
    let dir = tempfile::tempdir().unwrap();
    let csv = dir.path().join("secret.csv");
    std::fs::write(&csv, "a\n1\n").unwrap();
    let out_path = dir.path().join("out.csv");
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap().deny_files();
    for sql in [
        format!("SELECT * FROM read_csv('{}')", csv.display()),
        format!("SUMMARIZE SELECT * FROM read_csv('{}')", csv.display()),
        format!(
            "SELECT * FROM (SELECT * FROM read_json('{}')) s",
            csv.display()
        ),
        format!("COPY (SELECT 1) TO '{}'", out_path.display()),
        format!("ATTACH DATABASE '{}' AS x", csv.display()),
    ] {
        assert!(engine.execute(&sql).is_err(), "{sql}");
    }
    assert!(!out_path.exists());

    let open = SqlEngine::new(&store).unwrap();
    open.execute(&format!(
        "CREATE VIEW v AS SELECT * FROM read_csv('{}')",
        csv.display()
    ))
    .unwrap();
    assert!(open.execute("SELECT * FROM v").is_ok());
    assert!(engine.execute("SELECT * FROM v").is_err());
}

#[test]
fn whole_table_copy_keeps_lazily_loaded_columns() {
    let mut store = DocumentStore::new();
    store.add_str("# Title\n").unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let dir = tempfile::tempdir().unwrap();
    for sql in [
        "COPY blocks TO '{}'",
        "COPY blocks (block_type, content) TO '{}'",
    ] {
        let path = dir.path().join("blocks.json");
        engine
            .execute(&sql.replace("{}", &path.display().to_string()))
            .unwrap();
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("\"content\":\"Title\""),
            "{sql}"
        );
    }
}

#[test]
fn tsv_export_escapes_tabs_and_newlines() {
    let mut store = DocumentStore::new();
    store.add_str("```text\na\tb\nc\n```\n").unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("out.tsv");
    engine
        .execute(&format!(
            "COPY (SELECT content FROM blocks WHERE block_type = 'code') TO '{}'",
            path.display()
        ))
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "content\na\\tb\\nc\n"
    );
}

#[test]
fn unnest_join_applies_its_on_condition() {
    let mut store = DocumentStore::new();
    store
        .add_str_with_path("---\ntags: [api, ops]\n---\n# One\n", Some("one.md".into()))
        .unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("SELECT t.tag FROM documents d JOIN UNNEST(d.tags) AS t(tag) ON t.tag = 'api'")
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["api"]]);
    let out = engine
        .execute(
            "SELECT d.path, t.tag FROM documents d LEFT JOIN UNNEST(d.tags) AS t(tag) \
             ON t.tag = 'security'",
        )
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["one.md", "NULL"]]);
    assert!(
        engine
            .execute("SELECT 1 FROM documents d JOIN UNNEST(d.tags) AS t(tag) USING (tag)")
            .is_err()
    );
}

#[test]
fn window_aggregates_over_growing_and_fixed_frames() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(&format!(
            "{WINDOW_DATA} SELECT k, sum(x) OVER (ORDER BY k) AS run, count(*) OVER () AS c, \
             max(x) OVER (ORDER BY x) AS m, avg(x) OVER (ORDER BY k) AS a FROM t ORDER BY k LIMIT 3"
        ))
        .unwrap();
    assert_eq!(out.rows[0][1], Value::Int(1));
    assert_eq!(out.rows[1][1], Value::Int(3));
    assert_eq!(out.rows[2][1], Value::Int(5));
    assert!(out.rows.iter().all(|r| r[2] == out.rows[0][2]));
    assert_eq!(out.rows[1][4], Value::Float(1.5));
}

#[test]
fn unpartitioned_window_count_scales_linearly() {
    let mut store = DocumentStore::new();
    let md: String = (0..40_000).map(|i| format!("para {i}\n\n")).collect();
    store.add_str(&md).unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let started = std::time::Instant::now();
    let out = engine
        .execute("SELECT count(*) OVER () AS c, sum(pre) OVER (ORDER BY pre) AS s FROM blocks")
        .unwrap();
    assert_eq!(out.rows.len(), 40_000);
    assert_eq!(out.rows[0][0], Value::Int(40_000));
    assert!(started.elapsed().as_secs() < 5, "{:?}", started.elapsed());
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
fn read_markdown_bm25_ranks_by_term_frequency_without_a_store() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("a.md"),
        "widget widget widget gadget\n\nwidget plain filler text here\n\nunrelated words only\n",
    )
    .unwrap();
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(&format!(
            "SELECT content, bm25(content, 'widget') AS s FROM read_markdown('{}/*.md') \
             WHERE block_type = 'paragraph' ORDER BY s DESC",
            dir.path().display()
        ))
        .unwrap();
    let scores: Vec<f64> = out.rows.iter().map(|r| r[1].as_f64().unwrap()).collect();
    assert!(scores[0] > scores[1] && scores[1] > 0.0, "{scores:?}");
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
fn window_order_by_alias_on_empty_declared_table() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE TABLE pending (name TEXT)").unwrap();
    let out = engine
        .execute("SELECT ROW_NUMBER() OVER (ORDER BY name) AS rn FROM pending ORDER BY rn")
        .unwrap();
    assert!(out.text_rows().is_empty());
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
