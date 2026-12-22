use super::*;

fn engine_rows(sql: &str) -> (Vec<String>, Vec<String>) {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    for setup in [
        "CREATE VIEW a AS SELECT 1 AS k, 'a1' AS x UNION ALL SELECT 2, 'a2' UNION ALL SELECT NULL, 'a3'",
        "CREATE VIEW b AS SELECT 2 AS k, 'b2' AS y UNION ALL SELECT 3, 'b3'",
        "CREATE TABLE e (k TEXT, z TEXT)",
    ] {
        engine.execute(setup).unwrap();
    }
    let out = engine.execute(sql).unwrap();
    let mut rows: Vec<String> = out.text_rows().iter().map(|r| r.join("|")).collect();
    rows.sort();
    (out.columns.clone(), rows)
}

// Expected rows are what standard SQL gives for the same statements.
#[rstest::rstest]
#[case("SELECT a.x, b.y FROM a RIGHT JOIN b ON a.k = b.k", "x y", &["NULL|b3", "a2|b2"])]
#[case("SELECT a.x, b.y FROM a RIGHT OUTER JOIN b ON a.k < b.k", "x y", &["a1|b2", "a1|b3", "a2|b3"])]
#[case("SELECT a.x, b.y FROM a FULL JOIN b ON a.k = b.k", "x y", &["NULL|b3", "a1|NULL", "a2|b2", "a3|NULL"])]
#[case("SELECT * FROM a JOIN b USING (k)", "k x y", &["2|a2|b2"])]
#[case("SELECT * FROM a NATURAL JOIN b", "k x y", &["2|a2|b2"])]
#[case("SELECT * FROM a FULL JOIN b USING (k)", "k x y", &["1|a1|NULL", "2|a2|b2", "3|NULL|b3", "NULL|a3|NULL"])]
#[case("SELECT k, a.k, b.k FROM a RIGHT JOIN b USING (k)", "k k k", &["2|2|2", "3|NULL|3"])]
#[case("SELECT b.*, 1 AS one FROM a JOIN b USING (k)", "k y one", &["2|b2|1"])]
#[case("SELECT *, 1 AS one FROM b", "k y one", &["2|b2|1", "3|b3|1"])]
#[case("SELECT x, b.* FROM a JOIN b ON a.k = b.k", "x k y", &["a2|2|b2"])]
#[case("SELECT * FROM b LEFT JOIN e ON b.k = e.k", "k y k z", &["2|b2|NULL|NULL", "3|b3|NULL|NULL"])]
#[case("SELECT * FROM e RIGHT JOIN b ON b.k = e.k", "k z k y", &["NULL|NULL|2|b2", "NULL|NULL|3|b3"])]
#[case("SELECT * FROM b LEFT JOIN (SELECT k, y AS z FROM b WHERE k > 9) s ON b.k = s.k", "k y k z", &["2|b2|NULL|NULL", "3|b3|NULL|NULL"])]
#[case("SELECT * FROM a JOIN e USING (k)", "k x z", &[])]
#[case("SELECT * FROM (SELECT * FROM a JOIN b USING (k)) t", "k x y", &["2|a2|b2"])]
fn join_kinds(#[case] sql: &str, #[case] columns: &str, #[case] expected: &[&str]) {
    let (actual_columns, rows) = engine_rows(sql);
    assert_eq!(actual_columns.join(" "), columns, "{sql}");
    assert_eq!(rows, expected, "{sql}");
}
