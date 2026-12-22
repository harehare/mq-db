use super::*;

fn store() -> DocumentStore {
    let mut store = DocumentStore::new();

    for sql in [
        "CREATE TABLE a (x REAL)",
        "CREATE TABLE b (y INTEGER)",
        "CREATE TABLE j (id TEXT, tags TEXT)",
        "CREATE TABLE nn (id INTEGER, name TEXT NOT NULL)",
        "INSERT INTO a VALUES (2)",
        "INSERT INTO b VALUES (2)",
        "INSERT INTO j VALUES ('1', '[]')",
    ] {
        store.execute_sql_mut(sql).unwrap();
    }

    store
}

fn rows(store: &mut DocumentStore, sql: &str) -> Vec<String> {
    store
        .execute_sql_mut(sql)
        .unwrap()
        .text_rows()
        .into_iter()
        .map(|row| row.join(","))
        .collect()
}

/// An `IN` list long enough to be looked up as a set.
fn long_list(extra: &str) -> String {
    let numbers: Vec<String> = (1..=40).map(|n| n.to_string()).collect();
    format!("{}{extra}", numbers.join(", "))
}

#[test]
fn a_long_in_list_matches_like_a_short_one() {
    let mut store = store();
    let list = long_list("");

    assert_eq!(
        rows(&mut store, &format!("SELECT x FROM a WHERE x IN ({list})")),
        ["2"]
    );
    assert!(
        rows(
            &mut store,
            &format!("SELECT x FROM a WHERE x NOT IN ({list})")
        )
        .is_empty()
    );
    assert_eq!(
        rows(
            &mut store,
            &format!(
                "SELECT '1.5' IN ({}), 2.5 IN ({})",
                long_list(", 1.5"),
                long_list(", '2.5'")
            )
        ),
        ["true,true"]
    );
}

#[rstest::rstest]
#[case("SELECT j.id, e.value FROM j JOIN json_each(j.tags) e")]
#[case("SELECT j.id, e.v FROM j JOIN UNNEST(j.tags) e(v)")]
#[case("SELECT e.v, j.id FROM j JOIN UNNEST(j.tags) e(v) WHERE e.v = 'x'")]
#[case("SELECT b.y, v.score FROM b JOIN vector_search('j', 'tags', '[1]', 1) v ON b.y = v.id")]
fn a_join_that_yields_nothing_is_empty(#[case] sql: &str) {
    let mut store = store();
    store.execute_sql_mut("DELETE FROM j").unwrap();
    store
        .execute_sql_mut("INSERT INTO j VALUES ('1', '[]')")
        .unwrap();

    assert!(rows(&mut store, sql).is_empty(), "{sql}");
}

#[rstest::rstest]
#[case("SELECT x FROM a INTERSECT SELECT y FROM b", &["2"])]
#[case("SELECT x FROM a UNION SELECT y FROM b", &["2"])]
#[case("SELECT x FROM a EXCEPT SELECT y FROM b", &[])]
#[case("SELECT y FROM b WHERE match(y, '2')", &["2"])]
#[case("SELECT highlight(y, '2'), json_valid(y) FROM b", &["**2**,true"])]
#[case("SELECT CAST(x AS BOOLEAN) FROM a", &["true"])]
fn numeric_columns_behave_as_values(#[case] sql: &str, #[case] expected: &[&str]) {
    assert_eq!(rows(&mut store(), sql), expected, "{sql}");
}

#[rstest::rstest]
#[case("SELECT * FROM b WHERE 0 = 1", "y,integer")]
#[case("SELECT y AS z FROM b WHERE 0 = 1", "z,integer")]
#[case("SELECT x FROM a WHERE 0 = 1", "x,real")]
fn create_table_as_keeps_the_types_it_copies(#[case] query: &str, #[case] expected: &str) {
    let mut store = store();
    store
        .execute_sql_mut(&format!("CREATE TABLE copy AS {query}"))
        .unwrap();

    assert_eq!(rows(&mut store, "DESCRIBE copy"), [expected]);
}

#[rstest::rstest]
#[case("SELECT string_agg(content, ',' ORDER BY prre) FROM blocks", "prre")]
#[case("SELECT INTERVAL '1 day' + INTERVAL '2 days'", "INTERVAL")]
#[case(
    "INSERT INTO b VALUES (9) RETURNING row_number() OVER ()",
    "window function"
)]
fn mistakes_are_errors(#[case] sql: &str, #[case] message: &str) {
    let mut store = store();
    store.add_str("# a").unwrap();
    let error = store.execute_sql_mut(sql).unwrap_err().to_string();

    assert!(error.contains(message), "{sql}: {error}");
}

#[test]
fn insert_or_ignore_skips_rows_missing_a_not_null_value() {
    let mut store = store();

    assert_eq!(
        rows(
            &mut store,
            "INSERT OR IGNORE INTO nn VALUES (1, 'a'), (2, NULL) RETURNING id"
        ),
        ["1"]
    );
    assert!(
        store
            .execute_sql_mut("INSERT INTO nn VALUES (3, NULL) ON CONFLICT DO NOTHING")
            .is_err()
    );
}
