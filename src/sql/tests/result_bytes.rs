//! The bound on the text a statement builds, holds and returns.

use crate::sql::ParsedStatement;
use crate::{DocumentStore, QueryLimits, SqlEngine};
use rstest::rstest;

const LIMIT: usize = 1_000_000;

fn store() -> DocumentStore {
    let mut store = DocumentStore::new();
    store
        .add_str(&format!("# Title\n\n{}\n", "word ".repeat(60_000)))
        .unwrap();
    store
}

fn limited(store: &DocumentStore) -> SqlEngine<'_> {
    SqlEngine::new(store).unwrap().with_limits(QueryLimits {
        max_result_bytes: Some(LIMIT),
        ..Default::default()
    })
}

/// Each would hold 300 MB.
#[rstest]
#[case::projection("SELECT repeat('a', 1000000 + x * 0) FROM s")]
#[case::shared_constant("SELECT repeat('a', 1000000) FROM s")]
#[case::subquery("SELECT count(*) FROM (SELECT repeat('a', 1000000 + x * 0) AS r FROM s) AS q")]
#[case::cte(
    "WITH q AS (SELECT repeat('a', 1000000 + x * 0) AS r FROM s) SELECT count(*) FROM q a, q b"
)]
#[case::sort_key("SELECT x FROM s ORDER BY repeat('a', 1000000 + x * 0)")]
#[case::ranked("SELECT x FROM s ORDER BY repeat('a', 1000000 + x * 0) LIMIT 50000")]
#[case::group_key("SELECT count(*) FROM s GROUP BY repeat('a', 1000000 - x)")]
#[case::group_keys("SELECT count(*) FROM s GROUP BY x, repeat('a', 1000000 - x)")]
#[case::concat("SELECT length(string_agg(repeat('a', 1000000 + x * 0), '')) FROM s")]
#[case::array("SELECT length(json_group_array(repeat('a', 1000000 + x * 0))) FROM s")]
#[case::distinct("SELECT count(DISTINCT repeat('a', 1000000 - x)) FROM s")]
#[case::max_per_group(
    "SELECT count(*) FROM (SELECT x, max(repeat('a', 1000000 + x * 0)) AS m FROM s GROUP BY x) AS q"
)]
#[case::window_value("SELECT length(lag(repeat('a', 1000000 + x * 0)) OVER (ORDER BY x)) FROM s")]
#[case::window_input("SELECT count(repeat('a', 1000000 + x * 0)) OVER () FROM s")]
#[case::window_partition("SELECT row_number() OVER (PARTITION BY repeat('a', 1000000 - x)) FROM s")]
#[case::window_order("SELECT row_number() OVER (ORDER BY repeat('a', 1000000 - x)) FROM s")]
#[case::volatile("SELECT random() || repeat('a', 1000000 + x * 0) AS r FROM s ORDER BY r")]
fn text_past_the_limit_is_an_error(#[case] sql: &str) {
    let store = DocumentStore::new();
    let sql = sql.replace("FROM s", "FROM generate_series(1, 300) AS s(x)");
    let e = limited(&store).execute(&sql).unwrap_err();
    assert!(e.to_string().contains("bytes of text"), "{e}");
}

#[test]
fn a_change_past_the_limit_is_not_applied() {
    let store = DocumentStore::new();
    let engine = limited(&store);
    engine.execute("CREATE TABLE t (a TEXT)").unwrap();
    engine
        .execute("INSERT INTO t VALUES ('x'), ('x'), ('x')")
        .unwrap();

    for sql in [
        "UPDATE t SET a = repeat(a, 400000)",
        "INSERT INTO t SELECT repeat(a, 400000) FROM t",
        "INSERT INTO t VALUES (repeat('x', 400000)), (repeat('x', 400000)), (repeat('x', 400000))",
    ] {
        let e = engine.execute(sql).unwrap_err();
        assert!(e.to_string().contains("bytes of text"), "{sql}: {e}");
    }

    let out = engine
        .execute("SELECT count(*), max(length(a)) FROM t")
        .unwrap();
    assert_eq!(out.text_rows(), [["3", "1"]]);
}

/// The store's paragraph is 300 kB, and ten copies of it share their memory.
#[rstest]
#[case::read_only_within(
    "SELECT count(*) FROM blocks, generate_series(1, 10) AS s(x) WHERE content LIKE 'word%'"
)]
#[case::built_and_dropped(
    "SELECT count(*) FROM blocks, generate_series(1, 10) AS s(x) WHERE length(upper(content)) > 9"
)]
#[case::subqueries_in_turn(
    "SELECT x FROM generate_series(1, 10) AS s(x) \
     WHERE length((SELECT string_agg(upper(content), '') FROM blocks b WHERE b.id >= s.x * 0)) > 9"
)]
fn text_that_is_not_held_does_not_count(#[case] sql: &str) {
    limited(&store()).execute(sql).unwrap();
}

#[test]
fn stored_text_counts_in_the_result() {
    let store = store();
    let sql = |n| format!("SELECT content FROM blocks, generate_series(1, {n}) AS s(x)");

    limited(&store).execute(&sql(3)).unwrap();
    assert!(limited(&store).execute(&sql(4)).is_err());
    SqlEngine::new(&store).unwrap().execute(&sql(4)).unwrap();
}

#[test]
fn the_results_of_a_transaction_count_together() {
    let store = store();
    let select = ParsedStatement::parse("SELECT content FROM blocks").unwrap();

    let run = |n| limited(&store).execute_transaction(&vec![select.clone(); n]);
    assert_eq!(run(3).unwrap().len(), 3);
    assert_eq!(run(4).unwrap_err().statement, Some(3));
}

#[test]
fn one_statement_leaves_the_next_its_whole_limit() {
    let store = DocumentStore::new();
    let engine = limited(&store);

    for _ in 0..3 {
        engine.execute("SELECT repeat('a', 900000)").unwrap();
    }
}
