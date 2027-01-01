use super::*;

fn store() -> DocumentStore {
    let mut store = DocumentStore::new();

    for i in 0..6 {
        let code = if i % 2 == 0 {
            "```rust\nfn f() {}\n```\n"
        } else {
            ""
        };
        store
            .add_str(&format!("# Doc {i}\n\ntext {i} [a](x.md)\n\n{code}"))
            .unwrap();
    }

    store
}

/// A `LIMIT`ed join must give the first rows of the whole one.
#[rstest]
#[case(
    "SELECT d.id, b.content FROM documents d JOIN blocks b ON b.document_id = d.id",
    3,
    0
)]
#[case(
    "SELECT d.id, b.content FROM documents d JOIN blocks b ON d.id = b.document_id",
    4,
    5
)]
#[case(
    "SELECT * FROM documents d LEFT JOIN blocks b ON b.document_id = d.id AND b.lang = 'rust'",
    9,
    0
)]
#[case(
    "SELECT d.id, b.pre FROM documents d JOIN blocks b ON b.document_id = d.id WHERE b.content = 'Doc 4'",
    5,
    0
)]
#[case(
    "SELECT l.url, b.content FROM links l JOIN blocks b ON b.document_id = l.document_id",
    7,
    2
)]
#[case(
    "SELECT a.id, b.id FROM blocks a JOIN blocks b ON b.document_id = a.document_id",
    20,
    3
)]
#[case(
    "SELECT DISTINCT b.block_type FROM documents d JOIN blocks b ON b.document_id = d.id",
    3,
    0
)]
#[case(
    "SELECT d.id FROM documents d JOIN blocks b ON b.document_id = d.id",
    1000,
    0
)]
fn a_limited_join_gives_the_first_rows(
    #[case] query: &str,
    #[case] limit: usize,
    #[case] offset: usize,
) {
    let store = store();
    let engine = SqlEngine::new(&store).unwrap();
    let run = |sql: &str| engine.execute(sql).unwrap().text_rows();

    let whole = run(query);
    let expected: Vec<_> = whole.into_iter().skip(offset).take(limit).collect();

    assert!(!expected.is_empty());
    assert_eq!(
        run(&format!("{query} LIMIT {limit} OFFSET {offset}")),
        expected
    );
}

#[test]
fn a_limited_join_leaves_other_documents_unread() {
    let store = store();
    let engine = SqlEngine::new(&store).unwrap();
    let total = engine.execute("SELECT id FROM blocks").unwrap().rows.len();
    let plan = engine
        .execute(
            "EXPLAIN ANALYZE SELECT b.content FROM documents d \
             JOIN blocks b ON b.document_id = d.id LIMIT 2",
        )
        .unwrap()
        .text_rows()
        .concat()
        .join("\n");

    assert!(!plan.contains(&format!("rows={total} ")), "{plan}");
}
