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

#[rstest::rstest]
#[case(
    "SELECT x FROM a WHERE x IN (SELECT json_array_length(array_agg(x ORDER BY (SELECT 1))) FROM a)"
)]
#[case("SELECT array_agg(x ORDER BY (SELECT 1)) FROM a")]
fn subqueries_in_aggregate_clauses_are_resolved(#[case] sql: &str) {
    if let Err(e) = store().execute_sql_mut(sql) {
        panic!("{sql}: {e}");
    }
}

#[test]
fn a_subquery_in_a_window_specification_is_an_error() {
    let error = store()
        .execute_sql_mut("SELECT sum(x) OVER (ORDER BY (SELECT 1)) FROM a")
        .unwrap_err()
        .to_string();

    assert!(error.contains("subquery inside"), "{error}");
}

#[rstest::rstest]
#[case("INSERT INTO z VALUES ('-0.0')")]
#[case("INSERT INTO z VALUES (-0.0)")]
fn negative_zero_clashes_with_zero(#[case] sql: &str) {
    let mut store = store();
    store
        .execute_sql_mut("CREATE TABLE z (id INTEGER PRIMARY KEY)")
        .unwrap();
    store.execute_sql_mut("INSERT INTO z VALUES (0)").unwrap();

    assert!(store.execute_sql_mut(sql).is_err(), "{sql}");
}

#[rstest::rstest]
#[case("(1, 'b'), (2, 'c')")]
#[case("(3, 'a'), (1, 'z')")]
fn an_upsert_fails_at_the_first_uniqueness_violation(#[case] values: &str) {
    let mut store = store();
    store
        .execute_sql_mut("CREATE TABLE u (id INTEGER PRIMARY KEY, name TEXT UNIQUE)")
        .unwrap();
    store
        .execute_sql_mut("INSERT INTO u VALUES (1, 'a'), (2, 'b')")
        .unwrap();
    let sql = format!(
        "INSERT INTO u VALUES {values} ON CONFLICT (id) DO UPDATE SET name = excluded.name"
    );

    assert!(store.execute_sql_mut(&sql).is_err(), "{sql}");
    assert_eq!(
        rows(&mut store, "SELECT * FROM u ORDER BY id"),
        ["1,a", "2,b"]
    );
}

#[test]
fn a_limited_join_expands_json_for_each_left_row() {
    let mut store = store();
    store.add_str("# a").unwrap();
    let sql = "SELECT e.key FROM documents d JOIN json_each(json_object('id', d.id)) e \
               ON d.id = e.value LIMIT 1";

    assert_eq!(rows(&mut store, sql), ["id"]);
}

#[rstest::rstest]
#[case("SELECT e.key FROM a, b LEFT JOIN json_each('{\"k\":1}') e ON false", &["NULL"])]
#[case("SELECT e.key FROM a, b LEFT JOIN json_each('{}') e ON true", &["NULL"])]
#[case("SELECT b.y FROM a, b LEFT JOIN nn ON nn.id = b.y", &["2"])]
#[case("SELECT nn.id FROM a, b LEFT JOIN nn ON nn.id = b.y", &["NULL"])]
#[case("SELECT b.y FROM a, b JOIN a AS c ON false", &[])]
#[case("WITH j(k, v, t) AS (SELECT * FROM json_each('{}')) SELECT * FROM j", &[])]
#[case("SELECT sum(DISTINCT v) FROM (VALUES (1), (1.0), (2)) t(v)", &["3"])]
#[case("SELECT json_set('{}', '$.a.b[9]', 1)", &["{}"])]
#[case("SELECT json_set('[]', '$[0].a[9]', 1)", &["[]"])]
fn joins_and_functions_from_review(#[case] sql: &str, #[case] expected: &[&str]) {
    assert_eq!(rows(&mut store(), sql), expected, "{sql}");
}

#[rstest::rstest]
#[case("SELECT * FROM json_each('{}')")]
#[case("SELECT * FROM a, json_each('{}') e")]
fn empty_json_expansions_keep_their_columns(#[case] sql: &str) {
    let columns = store().execute_sql_mut(sql).unwrap().columns;

    assert!(columns.iter().any(|c| c.ends_with("type")), "{columns:?}");
}
#[rstest::rstest]
#[case("SELECT * FROM l, m JOIN n USING (id)", &["label", "id"], "tag,1")]
#[case("SELECT * FROM l, m NATURAL JOIN n", &["label", "id"], "tag,1")]
#[case("SELECT * FROM l, m JOIN n USING (id) JOIN m AS o USING (id)", &["label", "id"], "tag,1")]
#[case("SELECT * FROM m, l JOIN n ON true", &["id", "label", "id"], "1,tag,1")]
#[case("SELECT * FROM m JOIN n USING (id), l", &["id", "label"], "1,tag")]
#[case("SELECT * FROM l, m, m AS o JOIN n USING (id)", &["label", "id", "id"], "tag,1,1")]
fn using_keys_stay_in_their_comma_item(
    #[case] sql: &str,
    #[case] columns: &[&str],
    #[case] row: &str,
) {
    let mut store = store();
    for setup in [
        "CREATE TABLE l (label TEXT)",
        "CREATE TABLE m (id INTEGER)",
        "CREATE TABLE n (id INTEGER)",
        "CREATE TABLE copy (label TEXT, id TEXT)",
        "INSERT INTO l VALUES ('tag')",
        "INSERT INTO m VALUES (1)",
        "INSERT INTO n VALUES (1)",
    ] {
        store.execute_sql_mut(setup).unwrap();
    }

    assert_eq!(
        store.execute_sql_mut(sql).unwrap().columns,
        columns,
        "{sql}"
    );
    assert_eq!(rows(&mut store, sql), [row], "{sql}");

    if columns == ["label", "id"] {
        store
            .execute_sql_mut(&format!("INSERT INTO copy {sql}"))
            .unwrap();
        assert_eq!(rows(&mut store, "SELECT * FROM copy"), [row], "{sql}");
    }
}

#[rstest::rstest]
#[case("SELECT array_agg(x ORDER BY (SELECT -a.x), x) FROM a")]
#[case("SELECT array_agg(x ORDER BY (SELECT -x)) FROM a")]
#[case("SELECT array_agg((SELECT -a.x)) FROM a")]
#[case("SELECT sum((SELECT max(y) FROM b WHERE y > a.x)) FROM a")]
#[case("SELECT x, count(*), (SELECT a.x) FROM a GROUP BY x")]
#[case("SELECT count(*) FROM a HAVING max((SELECT a.x)) > 0")]
fn correlated_subqueries_in_aggregate_queries_are_errors(#[case] sql: &str) {
    let error = store().execute_sql_mut(sql).unwrap_err().to_string();

    assert!(error.contains("correlated subquery"), "{sql}: {error}");
}

#[rstest::rstest]
#[case("SELECT (SELECT max(a.x) FROM a) FROM a", "2")]
#[case("SELECT (SELECT (SELECT max(y) FROM b)) FROM a", "2")]
#[case("SELECT array_agg(x ORDER BY (SELECT max(y) FROM b)) FROM a", "[2.0]")]
fn uncorrelated_subqueries_in_the_select_list_still_run(#[case] sql: &str, #[case] expected: &str) {
    assert_eq!(rows(&mut store(), sql), [expected], "{sql}");
}

#[rstest::rstest]
#[case("SELECT o.k, (SELECT max(n) FROM r WHERE r.k = o.k) FROM r o", &["a,1", "b,9"])]
#[case("SELECT k, (SELECT max(n) FROM r AS i WHERE i.k = r.k) FROM r LIMIT 1", &["a,1"])]
#[case("SELECT o.k, (SELECT -o.n) AS neg FROM r o ORDER BY neg", &["b,-9", "a,-1"])]
#[case("SELECT k, (SELECT -n) FROM r ORDER BY 2", &["b,-9", "a,-1"])]
#[case("SELECT o.n + (SELECT max(n) FROM r i WHERE i.k = o.k) FROM r o", &["2", "18"])]
#[case("SELECT o.k, (SELECT (SELECT max(n) FROM r i WHERE i.k = o.k)) FROM r o", &["a,1", "b,9"])]
#[case(
    "SELECT o.k, EXISTS (SELECT 1 FROM r i WHERE i.n > o.n) FROM r o",
    &["a,true", "b,false"]
)]
#[case(
    "WITH c AS (SELECT * FROM r) SELECT o.k, (SELECT n FROM c WHERE c.k = o.k) FROM r o",
    &["a,1", "b,9"]
)]
#[case(
    "SELECT o.k, (SELECT -o.n), row_number() OVER (ORDER BY o.n DESC) FROM r o ORDER BY o.k",
    &["a,-1,2", "b,-9,1"]
)]
#[case(
    "SELECT * FROM (SELECT *, (SELECT -o.n) AS neg FROM r o) t",
    &["a,1,-1", "b,9,-9"]
)]
fn correlated_subqueries_in_the_select_list_read_their_row(
    #[case] sql: &str,
    #[case] expected: &[&str],
) {
    let mut store = store();
    for setup in [
        "CREATE TABLE r (k TEXT, n INTEGER)",
        "INSERT INTO r VALUES ('a', 1), ('b', 9)",
    ] {
        store.execute_sql_mut(setup).unwrap();
    }

    assert_eq!(rows(&mut store, sql), expected, "{sql}");
}

#[rstest::rstest]
#[case("SELECT k FROM r o ORDER BY (SELECT -o.n)", &["b", "a"])]
#[case("SELECT k FROM r o ORDER BY (SELECT -o.n) LIMIT 1", &["b"])]
#[case("SELECT k FROM r o ORDER BY (SELECT max(n) FROM r i WHERE i.k = o.k) DESC", &["b", "a"])]
#[case("SELECT * FROM r o ORDER BY (SELECT -o.n)", &["b,9", "a,1"])]
#[case("SELECT k FROM r ORDER BY n * (SELECT -1)", &["b", "a"])]
#[case("SELECT k FROM r ORDER BY (SELECT 2), k DESC", &["b", "a"])]
#[case("SELECT n FROM r UNION ALL SELECT n FROM r ORDER BY n * (SELECT -1)", &["9", "9", "1", "1"])]
fn subqueries_in_order_by_sort_the_rows(#[case] sql: &str, #[case] expected: &[&str]) {
    let mut store = store();
    for setup in [
        "CREATE TABLE r (k TEXT, n INTEGER)",
        "INSERT INTO r VALUES ('a', 1), ('b', 9)",
    ] {
        store.execute_sql_mut(setup).unwrap();
    }

    assert_eq!(rows(&mut store, sql), expected, "{sql}");
}

#[rstest::rstest]
#[case("SELECT x, count(*) FROM a GROUP BY x ORDER BY (SELECT -a.x)")]
#[case("SELECT x FROM a UNION SELECT y FROM b ORDER BY (SELECT -x)")]
fn unsupported_correlated_sort_keys_are_errors(#[case] sql: &str) {
    let error = store().execute_sql_mut(sql).unwrap_err().to_string();

    assert!(error.contains("correlated subquery"), "{sql}: {error}");
}

#[rstest::rstest]
// A window call survives the binding of a subquery beside it.
#[case(
    "SELECT row_number() OVER (ORDER BY o.n) + (SELECT o.n) FROM r o ORDER BY o.n",
    &["2", "11"]
)]
#[case(
    "SELECT sum((SELECT o.n)) OVER (ORDER BY o.n) FROM r o ORDER BY o.n",
    &["1", "10"]
)]
// A subquery's own sort names win over outer columns.
#[case(
    "SELECT n FROM r WHERE (SELECT 1 AS n UNION ALL SELECT 2 ORDER BY n DESC LIMIT 1) = 2 ORDER BY k",
    &["1", "9"]
)]
#[case(
    "SELECT n FROM r WHERE (SELECT 2 AS n ORDER BY n) = 2 ORDER BY k",
    &["1", "9"]
)]
// A bare name no inner table has is read from the outer row.
#[case(
    "SELECT o.k, (SELECT count(*) FROM s WHERE s.m = n) FROM r o ORDER BY o.k",
    &["a,1", "b,0"]
)]
#[case(
    "SELECT k FROM r WHERE EXISTS (SELECT 1 FROM s WHERE m = n)",
    &["a"]
)]
#[case(
    "SELECT o.k, (SELECT count(*) FROM (SELECT m FROM s) t WHERE m = n) FROM r o ORDER BY o.k",
    &["a,1", "b,0"]
)]
// Inner columns and output aliases still come first.
#[case(
    "SELECT o.k, (SELECT m AS n FROM s ORDER BY n DESC LIMIT 1) FROM r o ORDER BY o.k",
    &["a,3", "b,3"]
)]
// An outer integer sort key is a constant, not a position.
#[case(
    "SELECT (SELECT s.m FROM s ORDER BY o.n, s.m DESC LIMIT 1) FROM r o ORDER BY o.k",
    &["3", "3"]
)]
#[case("SELECT (SELECT unnest.unnest) FROM UNNEST('[7,8]')", &["7", "8"])]
#[case(
    "SELECT (SELECT max(unnest.unnest) FROM UNNEST('[5]')) FROM UNNEST('[7,8]')",
    &["5", "5"]
)]
fn subqueries_resolve_names_from_the_nearest_scope(#[case] sql: &str, #[case] expected: &[&str]) {
    let mut store = store();
    for setup in [
        "CREATE TABLE r (k TEXT, n INTEGER)",
        "INSERT INTO r VALUES ('a', 1), ('b', 9)",
        "CREATE TABLE s (m INTEGER)",
        "INSERT INTO s VALUES (1), (3)",
    ] {
        store.execute_sql_mut(setup).unwrap();
    }

    assert_eq!(rows(&mut store, sql), expected, "{sql}");
}
