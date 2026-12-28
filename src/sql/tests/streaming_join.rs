use crate::{DocumentStore, QueryLimits, SqlEngine};

fn engine_tables(engine: &SqlEngine<'_>) {
    for sql in [
        "CREATE TABLE l (id INT, k INT, s TEXT)",
        "CREATE TABLE r (k INT, name TEXT)",
        "INSERT INTO l SELECT value, value % 7, 'x' || (value % 3) FROM generate_series(1, 200)",
        "INSERT INTO r VALUES (0, 'a'), (1, 'b'), (1, 'c'), (2, NULL), (9, 'z')",
    ] {
        engine.execute(sql).unwrap();
    }
}

/// A derived table on the left keeps a query off the streaming path.
#[rstest::rstest]
#[case::count("SELECT count(*) FROM {l} JOIN r ON l.k = r.k")]
#[case::group("SELECT r.name, count(*), sum(l.id) FROM {l} JOIN r ON l.k = r.k GROUP BY r.name")]
#[case::group_order(
    "SELECT l.s, count(*) FROM {l} LEFT JOIN r ON l.k = r.k GROUP BY l.s ORDER BY 2 DESC, 1 LIMIT 2"
)]
#[case::having(
    "SELECT r.name FROM {l} JOIN r ON l.k = r.k GROUP BY r.name HAVING count(*) > 1 ORDER BY r.name"
)]
#[case::all("SELECT l.id, r.name FROM {l} LEFT JOIN r ON l.k = r.k")]
#[case::distinct("SELECT DISTINCT r.name FROM {l} JOIN r ON l.k = r.k WHERE l.id > 10")]
#[case::best(
    "SELECT l.id, r.name FROM {l} JOIN r ON l.k = r.k ORDER BY r.name, l.id DESC LIMIT 5 OFFSET 3"
)]
#[case::alias_order("SELECT l.id AS n FROM {l} JOIN r ON l.k = r.k ORDER BY n DESC LIMIT 4")]
#[case::filtered("SELECT count(*) FROM {l} LEFT JOIN r ON l.k = r.k WHERE r.name IS NULL")]
#[case::empty("SELECT count(*) FROM {l} JOIN r ON l.k = r.k WHERE l.id < 0")]
fn a_streamed_join_returns_what_a_materialised_one_does(#[case] sql: &str) {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine_tables(&engine);
    let run = |left: &str| engine.execute(&sql.replace("{l}", left)).unwrap();
    let streamed = run("l");
    let materialised = run("(SELECT * FROM l) l");

    assert_eq!(streamed.columns, materialised.columns);
    assert_eq!(streamed.rows, materialised.rows);
}

#[rstest::rstest]
#[case::count("SELECT count(*) FROM l JOIN r ON l.k = r.k")]
#[case::all("SELECT l.id FROM l JOIN r ON l.k = r.k")]
#[case::best("SELECT l.id FROM l JOIN r ON l.k = r.k ORDER BY l.id LIMIT 1")]
fn a_streamed_join_keeps_to_the_row_limit(#[case] sql: &str) {
    let store = DocumentStore::new();
    let setup = SqlEngine::new(&store).unwrap();
    engine_tables(&setup);
    let engine = SqlEngine::new(&store).unwrap().with_limits(QueryLimits {
        max_intermediate_rows: Some(50),
        ..Default::default()
    });

    let error = engine.execute(sql).unwrap_err().to_string();

    assert!(error.contains("intermediate rows"), "{error}");
}

#[rstest::rstest]
#[case::count("SELECT count(*) FROM a JOIN b ON a.k = b.k JOIN c ON b.k = c.k")]
#[case::all("SELECT a.k FROM a JOIN b ON a.k = b.k JOIN c ON b.k = c.k")]
#[case::best("SELECT a.k FROM a JOIN b ON a.k = b.k JOIN c ON b.k = c.k ORDER BY a.k LIMIT 1")]
#[case::limit("SELECT a.k FROM a JOIN b ON a.k = b.k JOIN c ON b.k = c.k LIMIT 1")]
fn an_earlier_join_keeps_to_the_row_limit(#[case] sql: &str) {
    let store = DocumentStore::new();
    let setup = SqlEngine::new(&store).unwrap();

    for sql in [
        "CREATE TABLE a (k INT)",
        "CREATE TABLE b (k INT)",
        "CREATE TABLE c (k INT)",
        "INSERT INTO a SELECT 1 FROM generate_series(1, 10)",
        "INSERT INTO b SELECT 1 FROM generate_series(1, 10)",
        "INSERT INTO c VALUES (2)",
    ] {
        setup.execute(sql).unwrap();
    }

    let run = |max| {
        SqlEngine::new(&store)
            .unwrap()
            .with_limits(QueryLimits {
                max_intermediate_rows: Some(max),
                ..Default::default()
            })
            .execute(sql)
    };

    let error = run(50).unwrap_err().to_string();
    assert!(error.contains("intermediate rows"), "{error}");
    assert!(run(100).is_ok());
}
