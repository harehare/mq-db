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

#[rstest::rstest]
#[case::natural("SELECT count(*) FROM blocks a NATURAL JOIN blocks b", "10")]
#[case::using(
    "SELECT count(*) FROM blocks a JOIN blocks b USING (document_id, pre, section_path)",
    "10"
)]
#[case::cte(
    "WITH c AS (SELECT a.id FROM blocks a JOIN blocks b USING (id, section_path)) SELECT count(*) FROM c",
    "10"
)]
#[case::subquery(
    "SELECT count(*) FROM documents d WHERE EXISTS (SELECT 1 FROM blocks a JOIN blocks b USING (section_path) WHERE a.document_id = d.id)",
    "2"
)]
fn a_join_without_naming_it_elsewhere_keeps_its_rows(#[case] sql: &str, #[case] count: &str) {
    assert_eq!(column(sql), [count]);
}

#[rstest::rstest]
#[case::update(
    "UPDATE t SET n = 1 FROM blocks a JOIN blocks b USING (section_path, content) WHERE t.id = a.id"
)]
#[case::delete(
    "DELETE FROM t USING blocks a JOIN blocks b USING (section_path, content) WHERE t.id = a.id"
)]
fn a_change_reads_the_columns_its_join_uses(#[case] sql: &str) {
    let store = store();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE TABLE t (id INT, n INT)").unwrap();
    engine.execute("INSERT INTO t VALUES (1, 0)").unwrap();

    engine.execute(sql).unwrap();

    let left = engine.execute("SELECT * FROM t WHERE n = 0").unwrap();
    assert!(left.rows.is_empty(), "{:?}", left.rows);
}
