use crate::{DocumentStore, SqlEngine};

fn store() -> DocumentStore {
    let mut store = DocumentStore::new();
    store
        .add_str(
            "intro\n\n# Top\n\n## Architecture\n\nin arch\n\n### Deep \"quoted\"\n\ndeep\n\n## Other\n\nelsewhere\n",
        )
        .unwrap();
    store.add_str("# Second\n\nbody\n").unwrap();
    store
}

fn column(sql: &str) -> Vec<String> {
    let store = store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine.execute(sql).unwrap();
    out.rows.iter().map(|r| r[0].display()).collect()
}

#[rstest::rstest]
#[case("intro", "[]")]
#[case("Top", r#"["Top"]"#)]
#[case("in arch", r#"["Top","Architecture"]"#)]
#[case("deep", r#"["Top","Architecture","Deep \"quoted\""]"#)]
#[case("elsewhere", r#"["Top","Other"]"#)]
#[case("body", r#"["Second"]"#)]
fn a_block_knows_the_headings_it_is_under(#[case] content: &str, #[case] path: &str) {
    let sql = format!("SELECT section_path FROM blocks WHERE content = '{content}'");

    assert_eq!(column(&sql), [path]);
}

#[test]
fn a_section_is_found_without_subqueries() {
    let found = column(
        "SELECT content FROM blocks b WHERE array_contains(b.section_path, 'Architecture') ORDER BY pre",
    );

    assert_eq!(
        found,
        ["Architecture", "in arch", "Deep \"quoted\"", "deep"]
    );
}

#[rstest::rstest]
#[case("SELECT * FROM blocks")]
#[case("SELECT b.* FROM blocks b JOIN documents d ON d.id = b.document_id")]
#[case("SELECT * FROM (SELECT * FROM blocks) s")]
fn a_wildcard_leaves_it_out(#[case] sql: &str) {
    let store = store();
    let engine = SqlEngine::new(&store).unwrap();

    let columns = engine.execute(sql).unwrap().columns;

    assert!(
        !columns.iter().any(|c| c.contains("section_path")),
        "{columns:?}"
    );
}

#[rstest::rstest]
#[case(
    "SELECT s.section_path FROM (SELECT section_path FROM blocks WHERE section_path <> '[]') s LIMIT 1"
)]
#[case(
    "SELECT b.section_path FROM documents d JOIN blocks b ON b.document_id = d.id WHERE b.section_path <> '[]' LIMIT 1"
)]
#[case(
    "WITH c AS (SELECT section_path FROM blocks) SELECT * FROM c WHERE section_path <> '[]' LIMIT 1"
)]
fn it_is_read_through_joins_and_subqueries(#[case] sql: &str) {
    assert_eq!(column(sql), [r#"["Top"]"#]);
}
