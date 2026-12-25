use super::*;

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
fn a_limited_equijoin_with_a_scalar_subquery_stays_under_the_row_cap() {
    let store = DocumentStore::new();
    let setup = SqlEngine::new(&store).unwrap();
    let rows = vec!["(1)"; 50].join(",");

    for table in ["a", "b"] {
        setup
            .execute(&format!("CREATE TABLE {table} (k INTEGER)"))
            .unwrap();
        setup
            .execute(&format!("INSERT INTO {table} VALUES {rows}"))
            .unwrap();
    }

    let capped = SqlEngine::new(&store)
        .unwrap()
        .with_limits(crate::QueryLimits {
            max_intermediate_rows: Some(100),
            ..Default::default()
        });
    let out = capped
        .execute("SELECT a.k, (SELECT 2) FROM a JOIN b ON a.k = b.k LIMIT 1")
        .unwrap();

    assert_eq!(out.rows, [[Value::Int(1), Value::Int(2)]]);
}

const PAIRS: &str = "WITH t(k, x, y) AS (VALUES (1, 1, 1), (2, 1, 2), (3, 2, 2), (4, NULL, 4))";

#[rstest::rstest]
#[case("a.x = a.y")]
#[case("b.x = b.y")]
#[case("a.x = b.x AND a.y = a.k")]
#[case("a.y = a.k AND b.x = a.x")]
#[case("a.x = b.y")]
#[case("b.k = a.x")]
#[case("b.k = a.k + 1")]
#[case("a.x = b.x AND b.k = a.k + 1")]
#[case("a.x = b.x AND b.k - 1 = a.k AND a.y < 3")]
#[case("a.k + b.k = 4")]
#[case("a.x = b.x OR a.y = b.y")]
#[case("abs(a.k - 4) = b.k")]
#[case("a.k || '' = b.y || ''")]
#[case("a.x * 1.0 = b.k AND 1 = 1")]
#[case("coalesce(a.x, 4) = b.y")]
#[case("a.k = (SELECT 2) AND b.k = a.x")]
fn on_conditions_match_sqlite(
    #[case] on: &str,
    #[values("JOIN", "LEFT JOIN", "FULL JOIN")] join: &str,
) {
    assert_same_as_sqlite(&format!(
        "{PAIRS} SELECT a.k, b.k FROM t a {join} t b ON {on} ORDER BY a.k, b.k"
    ));
}
