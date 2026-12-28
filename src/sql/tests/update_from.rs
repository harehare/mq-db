use crate::{DocumentStore, SqlEngine, Value};

fn tables(engine: &SqlEngine<'_>) {
    for sql in [
        "CREATE TABLE t (id INT PRIMARY KEY, v TEXT)",
        "CREATE TABLE s (id INT, v TEXT)",
        "INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'c'), (NULL_ID, 'n')",
        "INSERT INTO s VALUES (1, 'x'), (1, 'y'), (3, 'z'), (NULL, 'w')",
    ] {
        engine.execute(&sql.replace("NULL_ID", "4")).unwrap();
    }
}

fn after(sql: &str) -> Vec<(i64, String)> {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    tables(&engine);
    engine.execute(sql).unwrap();
    let out = engine.execute("SELECT id, v FROM t ORDER BY id").unwrap();

    (0..out.rows.len())
        .map(|i| (out.get(i, "id").unwrap(), out.get(i, "v").unwrap()))
        .collect()
}

fn pairs(rows: &[(i64, &str)]) -> Vec<(i64, String)> {
    rows.iter().map(|&(i, v)| (i, v.to_string())).collect()
}

#[rstest::rstest]
#[case::first_match(
    "UPDATE t SET v = s.v FROM s WHERE t.id = s.id",
    &[(1, "x"), (2, "b"), (3, "z"), (4, "n")]
)]
#[case::aliases(
    "UPDATE t AS a SET v = a.v || b.v FROM s AS b WHERE a.id = b.id AND b.v <> 'x'",
    &[(1, "ay"), (2, "b"), (3, "cz"), (4, "n")]
)]
#[case::not_equality(
    "UPDATE t SET v = s.v FROM s WHERE t.id < s.id",
    &[(1, "z"), (2, "z"), (3, "c"), (4, "n")]
)]
#[case::itself(
    "UPDATE t SET v = o.v FROM t AS o WHERE o.id = t.id + 1",
    &[(1, "b"), (2, "c"), (3, "n"), (4, "n")]
)]
#[case::subquery_source(
    "UPDATE t SET v = m.v FROM (SELECT id, max(v) AS v FROM s GROUP BY id) m WHERE m.id = t.id",
    &[(1, "y"), (2, "b"), (3, "z"), (4, "n")]
)]
#[case::empty_source(
    "UPDATE t SET v = s.v FROM s WHERE t.id = s.id AND s.id > 100",
    &[(1, "a"), (2, "b"), (3, "c"), (4, "n")]
)]
#[case::using("DELETE FROM t USING s WHERE t.id = s.id", &[(2, "b"), (4, "n")])]
#[case::using_without_where("DELETE FROM t USING s", &[])]
#[case::using_nothing(
    "DELETE FROM t USING (SELECT id FROM s WHERE id > 100) s WHERE t.id = s.id",
    &[(1, "a"), (2, "b"), (3, "c"), (4, "n")]
)]
fn changes_the_rows_that_a_source_row_matches(#[case] sql: &str, #[case] want: &[(i64, &str)]) {
    assert_eq!(after(sql), pairs(want));
}

#[rstest::rstest]
#[case::same_name("UPDATE t SET v = 'q' FROM t WHERE t.id = 1", "alias")]
#[case::unknown("UPDATE t SET v = s.nope FROM s WHERE t.id = s.id", "unknown column")]
#[case::unknown_table("DELETE FROM t USING nope WHERE t.id = nope.id", "nope")]
#[case::correlated(
    "DELETE FROM t USING s WHERE EXISTS (SELECT 1 FROM s AS i WHERE i.id = t.id)",
    "correlated"
)]
fn refuses(#[case] sql: &str, #[case] message: &str) {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    tables(&engine);

    let error = engine.execute(sql).unwrap_err().to_string();

    assert!(error.contains(message), "{error}");
    let count = engine.execute("SELECT count(*) FROM t").unwrap();
    assert_eq!(count.rows[0][0], Value::Int(4));
}

#[test]
fn joins_blocks_and_returns_the_changed_rows() {
    let mut store = DocumentStore::new();
    store.add_str("# Guide\n\ntext\n").unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("CREATE TABLE n (word TEXT, seen TEXT)")
        .unwrap();
    engine
        .execute("INSERT INTO n VALUES ('text', NULL)")
        .unwrap();

    let out = engine
        .execute(
            "UPDATE n SET seen = b.section_path FROM blocks b WHERE b.content = n.word \
             RETURNING seen",
        )
        .unwrap();

    assert_eq!(out.rows, vec![vec![Value::str(r#"["Guide"]"#)]]);
}
