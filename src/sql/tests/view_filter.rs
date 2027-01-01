use super::*;

fn engine(store: &DocumentStore) -> SqlEngine<'_> {
    let engine = SqlEngine::new(store).unwrap();

    for sql in [
        "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT, n INTEGER)",
        "INSERT INTO t VALUES (1, 'a', 10), (2, 'B', NULL), (3, '3', 30)",
    ] {
        engine.execute(sql).unwrap();
    }

    engine
}

fn store() -> DocumentStore {
    let mut store = DocumentStore::new();

    for i in 0..4 {
        store.add_str(&format!("# Doc {i}\n\ntext {i}\n")).unwrap();
    }

    store
}

/// The view is compared with a `LIMIT`ed copy of itself, which is never narrowed.
#[rstest]
#[case("SELECT * FROM blocks", "document_id = 2")]
#[case("SELECT content, document_id AS doc FROM blocks", "doc = 2")]
#[case("SELECT content, document_id AS doc FROM blocks", "v.doc IN (1, 3)")]
#[case(
    "SELECT content AS document_id, document_id AS content FROM blocks",
    "content = 1"
)]
#[case(
    "SELECT content FROM blocks b WHERE b.document_id > 0 OR b.pre = 0",
    "content = 'Doc 0'"
)]
#[case(
    "SELECT b.id, b.content FROM blocks b ORDER BY b.content DESC",
    "id = 3"
)]
#[case(
    "SELECT id, upper(content) AS u FROM blocks",
    "u = 'TEXT 1' AND id > 0"
)]
#[case("SELECT document_id, document_id FROM blocks", "document_id = 1")]
#[case("SELECT content, document_id FROM blocks", "document_id = 99")]
#[case("SELECT content FROM blocks", "content = \"content\"")]
#[case("SELECT lower(content), id AS lower FROM blocks", "lower = 'doc 0'")]
#[case(
    "SELECT upper(content), document_id AS upper FROM blocks",
    "upper = 'TEXT 1'"
)]
#[case("SELECT 1 + 1, id AS col0 FROM blocks", "col0 = 2")]
#[case("SELECT * FROM t", "name = 'b'")]
#[case("SELECT * FROM t", "name = 3")]
#[case("SELECT id AS k, n FROM t", "k = 2 AND n IS NULL")]
#[case("SELECT id AS n, n AS id FROM t", "n = 1")]
fn filtering_a_view_matches_filtering_its_rows(#[case] body: &str, #[case] condition: &str) {
    let store = store();
    let engine = engine(&store);
    let run = |sql: String| {
        engine
            .execute(&sql)
            .map(|o| (o.columns.clone(), o.text_rows()))
    };

    engine.execute(&format!("CREATE VIEW v AS {body}")).unwrap();
    engine
        .execute(&format!("CREATE VIEW whole AS {body} LIMIT 1000"))
        .unwrap();

    let narrowed = run(format!("SELECT * FROM v WHERE {condition}"));
    let whole = run(format!("SELECT * FROM whole AS v WHERE {condition}"));

    assert_eq!(
        narrowed.map_err(|e| e.to_string()),
        whole.map_err(|e| e.to_string())
    );
}

#[test]
fn a_view_is_narrowed_to_the_documents_asked_for() {
    let store = store();
    let engine = engine(&store);
    engine
        .execute("CREATE VIEW v AS SELECT content, document_id AS doc FROM blocks")
        .unwrap();
    let plan = engine
        .execute("EXPLAIN ANALYZE SELECT content FROM v WHERE doc = 2")
        .unwrap()
        .text_rows()
        .concat()
        .join("\n");

    assert!(plan.contains("3/4 document(s) skipped"), "{plan}");
}
