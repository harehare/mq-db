use super::*;

#[rstest]
#[case("row_number() OVER (PARTITION BY g ORDER BY k)")]
#[case("row_number() OVER (ORDER BY k DESC)")]
#[case("rank() OVER (PARTITION BY g ORDER BY x)")]
#[case("dense_rank() OVER (ORDER BY x)")]
#[case("percent_rank() OVER (PARTITION BY g ORDER BY x)")]
#[case("cume_dist() OVER (ORDER BY x)")]
#[case("ntile(3) OVER (ORDER BY k)")]
#[case("lag(x) OVER (PARTITION BY g ORDER BY k)")]
#[case("lead(x, 2, -1) OVER (ORDER BY k)")]
#[case("first_value(x) OVER (PARTITION BY g ORDER BY k DESC)")]
#[case("last_value(x) OVER (PARTITION BY g ORDER BY k)")]
#[case("nth_value(x, 2) OVER (PARTITION BY g ORDER BY k)")]
#[case("sum(x) OVER (PARTITION BY g)")]
#[case("sum(x) OVER (PARTITION BY g ORDER BY x)")]
#[case("count(*) OVER ()")]
#[case("count(x) OVER (ORDER BY k)")]
#[case("avg(x) OVER (ORDER BY k ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING)")]
#[case("min(x) OVER (ORDER BY k ROWS BETWEEN 2 PRECEDING AND CURRENT ROW)")]
#[case("max(x) OVER (PARTITION BY g ORDER BY k ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING)")]
#[case("sum(k) OVER (ORDER BY k ROWS BETWEEN 3 PRECEDING AND 2 PRECEDING)")]
#[case("group_concat(x) OVER (PARTITION BY g ORDER BY k)")]
#[case("group_concat(k, '/') OVER (ORDER BY k ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING)")]
#[case("json_group_array(x) OVER (ORDER BY k)")]
#[case("count(*) FILTER (WHERE x > 1) OVER (PARTITION BY g ORDER BY k)")]
#[case("sum(k) FILTER (WHERE x IS NOT NULL) OVER (ORDER BY k)")]
#[case("max(k) FILTER (WHERE x > 1) OVER (ORDER BY k ROWS BETWEEN 2 PRECEDING AND CURRENT ROW)")]
fn window_functions_match_sqlite(#[case] call: &str) {
    assert_same_as_sqlite(&format!(
        "{WINDOW_DATA} SELECT g, x, k, {call} AS w FROM t ORDER BY k"
    ));
}

#[test]
fn qualify_named_windows_and_window_order_by() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(&format!(
            "{WINDOW_DATA} SELECT g, k, row_number() OVER w AS rn FROM t \
             WINDOW w AS (PARTITION BY g ORDER BY k DESC) QUALIFY rn = 1 ORDER BY g"
        ))
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![
            vec!["a", "3", "1"],
            vec!["b", "6", "1"],
            vec!["c", "7", "1"]
        ]
    );

    let out = engine
        .execute(&format!(
            "{WINDOW_DATA} SELECT * FROM t QUALIFY row_number() OVER (PARTITION BY g ORDER BY k) = 2"
        ))
        .unwrap();
    assert_eq!(
        out.columns,
        vec!["g", "x", "k"],
        "hidden window columns stay hidden"
    );
    assert_eq!(out.rows.len(), 2);

    let out = engine
        .execute(&format!(
            "{WINDOW_DATA} SELECT k FROM t ORDER BY lag(k) OVER (ORDER BY k) DESC NULLS LAST LIMIT 1"
        ))
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["7"]]);

    let err = engine
        .execute(&format!(
            "{WINDOW_DATA} SELECT g, count(*), rank() OVER () FROM t GROUP BY g"
        ))
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("window functions cannot be combined")
    );
}

#[test]
fn window_over_blocks_numbers_sections_per_document() {
    let mut store = DocumentStore::new();
    store.add_str("# A\n\n## A1\n\n## A2\n").unwrap();
    store.add_str("# B\n\n## B1\n").unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(
            "SELECT content, row_number() OVER (PARTITION BY document_id ORDER BY pre) AS n \
             FROM blocks WHERE block_type = 'heading' AND depth = 2 ORDER BY content",
        )
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![vec!["A1", "1"], vec!["A2", "2"], vec!["B1", "1"]]
    );
}

#[test]
fn window_aggregates_over_growing_and_fixed_frames() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(&format!(
            "{WINDOW_DATA} SELECT k, sum(x) OVER (ORDER BY k) AS run, count(*) OVER () AS c, \
             max(x) OVER (ORDER BY x) AS m, avg(x) OVER (ORDER BY k) AS a FROM t ORDER BY k LIMIT 3"
        ))
        .unwrap();
    assert_eq!(out.rows[0][1], Value::Int(1));
    assert_eq!(out.rows[1][1], Value::Int(3));
    assert_eq!(out.rows[2][1], Value::Int(5));
    assert!(out.rows.iter().all(|r| r[2] == out.rows[0][2]));
    assert_eq!(out.rows[1][4], Value::Float(1.5));
}

#[test]
fn unpartitioned_window_aggregates_scale() {
    let mut store = DocumentStore::new();
    let md: String = (0..40_000).map(|i| format!("para {i}\n\n")).collect();
    store.add_str(&md).unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let started = std::time::Instant::now();
    let out = engine
        .execute(
            "SELECT count(*) OVER () AS c, sum(pre) OVER (ORDER BY pre) AS s, \
             median(pre) OVER (ORDER BY pre) AS m FROM blocks",
        )
        .unwrap();
    assert_eq!(out.rows.len(), 40_000);
    assert_eq!(out.rows[0][0], Value::Int(40_000));
    assert!(started.elapsed().as_secs() < 5, "{:?}", started.elapsed());
}

#[test]
fn window_order_by_alias_on_empty_declared_table() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE TABLE pending (name TEXT)").unwrap();
    let out = engine
        .execute("SELECT ROW_NUMBER() OVER (ORDER BY name) AS rn FROM pending ORDER BY rn")
        .unwrap();
    assert!(out.text_rows().is_empty());
}

#[rstest::rstest]
#[case::select_list("SELECT count(*), (SELECT row_number() OVER ()) FROM (VALUES (1), (2)) d")]
#[case::order_by(
    "SELECT count(*), 1 FROM (VALUES (1), (2)) d ORDER BY (SELECT row_number() OVER ())"
)]
fn a_window_inside_a_subquery_leaves_the_outer_aggregate_alone(#[case] sql: &str) {
    let store = DocumentStore::new();
    let rows = SqlEngine::new(&store).unwrap().execute(sql).unwrap().rows;

    assert_eq!(rows, [[Value::Int(2), Value::Int(1)]]);
}

#[rstest::rstest]
#[case::in_list("d.column1 IN (SELECT 1)")]
#[case::scalar("d.column1 = (SELECT 1)")]
#[case::exists("d.column1 = 1 AND EXISTS (SELECT 1)")]
#[case::window_in_subquery("d.column1 IN (SELECT row_number() OVER ())")]
#[case::window_on_the_left("row_number() OVER (ORDER BY d.column1) IN (SELECT 1)")]
fn qualify_evaluates_uncorrelated_subqueries(#[case] predicate: &str) {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();

    for from in ["(VALUES (1), (2)) d", "t d"] {
        engine
            .execute("CREATE TABLE IF NOT EXISTS t (column1 INTEGER)")
            .unwrap();
        engine.execute("DELETE FROM t").unwrap();
        engine.execute("INSERT INTO t VALUES (1), (2)").unwrap();
        let sql = format!("SELECT d.column1 FROM {from} QUALIFY {predicate}");

        assert_eq!(
            engine.execute(&sql).unwrap().rows,
            [[Value::Int(1)]],
            "{sql}"
        );
    }
}

#[test]
fn a_correlated_subquery_in_qualify_is_rejected() {
    let store = DocumentStore::new();
    let sql = "SELECT d.column1 FROM (VALUES (1), (2)) d \
               QUALIFY d.column1 IN (SELECT d.column1)";
    let error = SqlEngine::new(&store).unwrap().execute(sql).unwrap_err();

    assert!(
        error.to_string().contains("correlated subquery in QUALIFY"),
        "{error}"
    );
}

#[rstest]
#[case("median(x) OVER (ORDER BY k)", &["4", "3", "2", "2.5"])]
#[case("median(x) OVER ()", &["2.5", "2.5", "2.5", "2.5"])]
#[case("median(x) OVER (ORDER BY k ROWS BETWEEN 1 PRECEDING AND CURRENT ROW)", &["4", "3", "1.5", "2"])]
#[case("count_if(x > 1) OVER (ORDER BY k)", &["1", "2", "2", "3"])]
#[case("bool_and(x > 1) OVER (ORDER BY k)", &["true", "true", "false", "false"])]
#[case("max_by(k, x) OVER (ORDER BY k)", &["1", "1", "1", "1"])]
#[case("min_by(k, x) OVER (ORDER BY k)", &["1", "2", "3", "3"])]
#[case("any_value(x) OVER (ORDER BY k DESC)", &["3", "3", "3", "3"])]
#[case("var_pop(x) OVER (ORDER BY k ROWS BETWEEN CURRENT ROW AND 1 FOLLOWING)", &["1", "0.25", "1", "0"])]
#[case("string_agg(x, '-') OVER (ORDER BY k)", &["4", "4-2", "4-2-1", "4-2-1-3"])]
#[case("array_agg(x) FILTER (WHERE x < 4) OVER (ORDER BY k)", &["NULL", "[2]", "[2,1]", "[2,1,3]"])]
fn every_aggregate_runs_over_a_window(#[case] call: &str, #[case] expected: &[&str]) {
    let store = DocumentStore::new();
    let sql =
        format!("SELECT {call} FROM (VALUES (1, 4), (2, 2), (3, 1), (4, 3)) t(k, x) ORDER BY k");
    let rows = SqlEngine::new(&store).unwrap().execute(&sql).unwrap();

    assert_eq!(rows.text_rows().concat(), expected, "{call}");
}

#[test]
fn a_running_text_aggregate_is_bounded() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let sql = "SELECT string_agg(repeat('x', 1000), ',') OVER (ORDER BY value) \
               FROM generate_series(1, 1000)";
    let error = engine.execute(sql).unwrap_err().to_string();

    assert!(error.contains("bytes of text"), "{error}");
}

#[test]
fn a_running_max_of_long_text_is_not_bounded() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let sql = "SELECT count(m) FROM (SELECT max(t.x) OVER (ORDER BY s.value) AS m \
               FROM (SELECT repeat('x', 1000000) AS x) t CROSS JOIN generate_series(1, 200) s) r";

    assert_eq!(engine.execute(sql).unwrap().text_rows(), [["200"]]);
}

#[test]
fn a_running_mode_prefers_the_value_seen_first() {
    let store = DocumentStore::new();
    let out = SqlEngine::new(&store)
        .unwrap()
        .execute(
            "SELECT mode(v) OVER (ORDER BY i) FROM \
             (VALUES (1, 'b'), (2, 'a'), (3, 'a'), (4, 'b'), (5, 'c')) t(i, v) ORDER BY i",
        )
        .unwrap();

    assert_eq!(out.text_rows().concat(), ["b", "b", "a", "b", "b"]);
}
