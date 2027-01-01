use super::*;

fn store() -> DocumentStore {
    let mut store = DocumentStore::new();

    for i in 0..5 {
        store
            .add_str(&format!("# Doc {i}\n\n[link](x{i}.md)\n\ntext {}\n", i % 2))
            .unwrap();
    }

    store
}

/// `+ 0` hides the id from pruning, so both spellings must agree.
#[rstest]
#[case("blocks", "document_id", "= 3")]
#[case("blocks", "document_id", "IN (2, 4, 99)")]
#[case("blocks", "document_id", "IN (4, 0, 2, 2)")]
#[case("blocks", "document_id", "IN (-1, 4294967299, 5)")]
#[case("links", "document_id", "IN (4, 2)")]
#[case("blocks", "document_id", "= 99")]
#[case("blocks", "document_id", "= 3.0")]
#[case("blocks", "document_id", "= '3'")]
#[case("blocks", "document_id", "IN (1, '3')")]
#[case("blocks", "document_id", "NOT IN (1, 3)")]
#[case("blocks", "document_id", "IN (SELECT id FROM documents WHERE id > 2)")]
#[case("blocks", "document_id", "= 1 AND document_id = 2")]
#[case("blocks", "document_id", "= 1 OR document_id = 2")]
#[case("links", "document_id", "= 3")]
#[case("documents", "id", "IN (1, 3)")]
#[case("blocks", "id", "= 3")]
#[case("blocks", "id", "IN (14, 0, 7, 7)")]
#[case("blocks", "id", "IN (-1, 15, 4294967299)")]
#[case("blocks", "id", "= '3'")]
#[case("blocks", "id", "= 3.0")]
#[case("blocks", "id", "NOT IN (1, 3)")]
fn pruning_by_document_id_keeps_every_match(
    #[case] table: &str,
    #[case] column: &str,
    #[case] condition: &str,
) {
    let store = store();
    let engine = SqlEngine::new(&store).unwrap();
    let rows = |condition: &str| {
        let sql = format!("SELECT * FROM {table} WHERE {condition}");
        engine.execute(&sql).unwrap().text_rows()
    };
    let plain = format!("{column} {condition}");
    let hidden = plain.replace(column, &format!("({column} + 0)"));

    if condition == "= 3" {
        assert!(!rows(&plain).is_empty());
    }

    assert_eq!(rows(&plain), rows(&hidden));
}

#[rstest]
#[case("id = 3 AND document_id = 1", "(id + 0) = 3 AND (document_id + 0) = 1")]
#[case("id = 3 AND document_id = 2", "(id + 0) = 3 AND (document_id + 0) = 2")]
#[case("id = 3 OR id = 9", "(id + 0) = 3 OR (id + 0) = 9")]
fn pruning_by_both_ids_keeps_every_match(#[case] plain: &str, #[case] hidden: &str) {
    let store = store();
    let engine = SqlEngine::new(&store).unwrap();
    let rows = |condition: &str| {
        let sql = format!("SELECT * FROM blocks WHERE {condition}");
        engine.execute(&sql).unwrap().text_rows()
    };

    assert_eq!(rows(plain), rows(hidden));
}

#[test]
fn explain_analyze_shows_the_skipped_documents() {
    let store = store();
    let engine = SqlEngine::new(&store).unwrap();
    let rows = engine
        .execute("EXPLAIN ANALYZE SELECT content FROM blocks WHERE document_id = 3")
        .unwrap()
        .text_rows();
    let text = rows.concat().join("\n");

    assert!(text.contains("eligible via document_id"), "{text}");
    assert!(text.contains("4/5 document(s) skipped"), "{text}");
}

#[rstest]
#[case(
    "SELECT d.id FROM documents d WHERE EXISTS \
     (SELECT 1 FROM blocks b WHERE b.document_id = d.id AND b.content = 'text 1') ORDER BY 1",
    2
)]
#[case(
    "SELECT d.id FROM documents d WHERE NOT EXISTS \
     (SELECT 1 FROM blocks b WHERE b.document_id = d.id AND b.content = 'text 1') ORDER BY 1",
    3
)]
#[case(
    "SELECT d.id FROM documents d WHERE EXISTS \
     (SELECT count(*) FROM blocks b WHERE b.document_id = d.id + 100)",
    5
)]
#[case(
    "SELECT b.id FROM blocks b WHERE b.content = \
     (SELECT min(c.content) FROM blocks c WHERE c.document_id = b.document_id)",
    5
)]
fn correlated_subqueries_count(#[case] sql: &str, #[case] expected: usize) {
    let store = store();
    let engine = SqlEngine::new(&store).unwrap();

    assert_eq!(engine.execute(sql).unwrap().text_rows().len(), expected);
}

#[test]
fn a_volatile_subquery_runs_for_each_row() {
    let store = store();
    let engine = SqlEngine::new(&store).unwrap();
    let rows = engine
        .execute("SELECT (SELECT random() + d.id * 0) AS r FROM documents d")
        .unwrap()
        .text_rows();
    let distinct: std::collections::HashSet<_> = rows.iter().collect();

    assert_eq!(distinct.len(), rows.len());
}

#[test]
fn a_nested_correlated_subquery_uses_its_own_rows() {
    let store = store();
    let engine = SqlEngine::new(&store).unwrap();
    let rows = engine
        .execute(
            "SELECT d.id, (SELECT count(*) FROM documents e WHERE EXISTS \
             (SELECT 1 FROM documents f WHERE f.id = e.id AND f.id < d.id)) \
             FROM documents d ORDER BY d.id",
        )
        .unwrap()
        .text_rows();
    let counts: Vec<_> = rows.iter().map(|r| r[1].as_str()).collect();

    assert_eq!(counts, ["0", "1", "2", "3", "4"]);
}

#[test]
fn a_block_id_is_found_past_empty_documents() {
    let mut store = DocumentStore::new();

    for text in ["", "# a", "", "", "# b\n\ntext", ""] {
        store.add_str(text).unwrap();
    }

    let engine = SqlEngine::new(&store).unwrap();
    let content = |id: u32| {
        let sql = format!("SELECT content FROM blocks WHERE id = {id}");
        engine.execute(&sql).unwrap().text_rows()
    };

    assert_eq!(content(0), [["a"]]);
    assert_eq!(content(1), [["b"]]);
    assert_eq!(content(2), [["text"]]);
    assert!(content(3).is_empty());
}

#[rstest]
#[case(
    "SELECT d.id, (SELECT count(*) FROM blocks i WHERE d.id = 1) FROM documents d WHERE d.id = 1",
    "15"
)]
#[case(
    "SELECT b.id, d.title FROM blocks b JOIN documents d ON d.id = b.document_id WHERE d.id = 4",
    "12"
)]
fn another_tables_id_does_not_place_a_block(#[case] sql: &str, #[case] expected: &str) {
    let store = store();
    let engine = SqlEngine::new(&store).unwrap();
    let rows = engine.execute(sql).unwrap().text_rows();

    assert!(
        rows.iter().flatten().any(|cell| cell == expected),
        "{rows:?}"
    );
}
