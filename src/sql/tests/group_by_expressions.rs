use super::*;

// Expressions in the SELECT list, HAVING and ORDER BY of a grouped query may
// mix group keys, aggregates and ordinary functions. The expected rows are what
// standard SQL gives for the same statements over the same data.

fn setup(engine: &SqlEngine) {
    for sql in [
        "CREATE VIEW t AS SELECT 1 AS id, 1 AS a, 1 AS b, 'x' AS s UNION ALL SELECT 2, 1, 2, 'y' UNION ALL SELECT 3, NULL, 1, NULL UNION ALL SELECT 4, NULL, NULL, 'x' UNION ALL SELECT 5, 2, NULL, 'z' UNION ALL SELECT 6, 2, 5, 'z' UNION ALL SELECT 7, 3, 7, 'w'",
        "CREATE VIEW l AS SELECT 1 AS id, 1 AS k, 'a' AS v UNION ALL SELECT 2, 2, 'b' UNION ALL SELECT 3, NULL, 'c' UNION ALL SELECT 4, NULL, 'd'",
        "CREATE VIEW r AS SELECT 1 AS id, 1 AS k, 'x' AS w UNION ALL SELECT 2, 2, 'y' UNION ALL SELECT 3, NULL, 'z' UNION ALL SELECT 4, 3, 'q'",
    ] {
        engine.execute(sql).unwrap();
    }
}

/// (statement, expected rows as `a|b|c` lines)
const CASES: &[(&str, &[&str])] = &[
    (
        "SELECT a, count(*) + 1 FROM t GROUP BY a ORDER BY a IS NULL, a",
        &["1|3", "2|3", "3|2", "NULL|3"],
    ),
    (
        "SELECT a, max(b) * 2 FROM t GROUP BY a ORDER BY a IS NULL, a",
        &["1|4", "2|10", "3|14", "NULL|2"],
    ),
    (
        "SELECT a, max(b) - min(b) FROM t GROUP BY a ORDER BY a IS NULL, a",
        &["1|1", "2|0", "3|0", "NULL|0"],
    ),
    (
        "SELECT a, CASE WHEN count(*) > 1 THEN 'many' ELSE 'one' END FROM t GROUP BY a ORDER BY a IS NULL, a",
        &["1|many", "2|many", "3|one", "NULL|many"],
    ),
    (
        "SELECT a, CASE WHEN a IS NULL THEN 'none' ELSE 'some' END FROM t GROUP BY a ORDER BY a IS NULL, a",
        &["1|some", "2|some", "3|some", "NULL|none"],
    ),
    (
        "SELECT a IS NULL, count(*) FROM t GROUP BY a ORDER BY a IS NULL, a",
        &["false|2", "false|2", "false|1", "true|2"],
    ),
    (
        "SELECT a + 1, count(*) FROM t GROUP BY a ORDER BY a IS NULL, a",
        &["2|2", "3|2", "4|1", "NULL|2"],
    ),
    (
        "SELECT coalesce(a, 0), count(*) FROM t GROUP BY a ORDER BY 1",
        &["0|2", "1|2", "2|2", "3|1"],
    ),
    (
        "SELECT upper(s), count(*) FROM t GROUP BY s ORDER BY s IS NULL, s",
        &["W|1", "X|2", "Y|1", "Z|2", "NULL|1"],
    ),
    (
        "SELECT a, coalesce(max(b), -1) FROM t GROUP BY a ORDER BY a IS NULL, a",
        &["1|2", "2|5", "3|7", "NULL|1"],
    ),
    (
        "SELECT a, max(b) IS NULL FROM t GROUP BY a ORDER BY a IS NULL, a",
        &["1|false", "2|false", "3|false", "NULL|false"],
    ),
    (
        "SELECT a, count(*) > 1 FROM t GROUP BY a ORDER BY a IS NULL, a",
        &["1|true", "2|true", "3|false", "NULL|true"],
    ),
    (
        "SELECT a, abs(min(b) - 3) FROM t GROUP BY a ORDER BY a IS NULL, a",
        &["1|2", "2|2", "3|4", "NULL|2"],
    ),
    ("SELECT count(*) + sum(b), max(a) FROM t", &["23|3"]),
    (
        "SELECT a, b, count(*) FROM t GROUP BY a, b ORDER BY a IS NULL, a, b IS NULL, b",
        &[
            "1|1|1",
            "1|2|1",
            "2|5|1",
            "2|NULL|1",
            "3|7|1",
            "NULL|1|1",
            "NULL|NULL|1",
        ],
    ),
    (
        "SELECT a + b, count(*) FROM t GROUP BY a + b ORDER BY (a + b) IS NULL, a + b",
        &["2|1", "3|1", "7|1", "10|1", "NULL|3"],
    ),
    (
        "SELECT a % 2, count(*) FROM t GROUP BY a % 2 ORDER BY (a % 2) IS NULL, a % 2",
        &["0|2", "1|3", "NULL|2"],
    ),
    (
        "SELECT a FROM t GROUP BY a HAVING a IS NOT NULL ORDER BY a",
        &["1", "2", "3"],
    ),
    ("SELECT a FROM t GROUP BY a HAVING a IS NULL", &["NULL"]),
    (
        "SELECT a FROM t GROUP BY a HAVING a IN (1, 2) ORDER BY a",
        &["1", "2"],
    ),
    (
        "SELECT a FROM t GROUP BY a HAVING a BETWEEN 1 AND 2 ORDER BY a",
        &["1", "2"],
    ),
    (
        "SELECT a FROM t GROUP BY a HAVING count(*) IN (1, 2) AND a IS NOT NULL ORDER BY a",
        &["1", "2", "3"],
    ),
    (
        "SELECT a FROM t GROUP BY a HAVING max(b) IS NOT NULL ORDER BY a IS NULL, a",
        &["1", "2", "3", "NULL"],
    ),
    (
        "SELECT a FROM t GROUP BY a HAVING max(b) BETWEEN 2 AND 5 ORDER BY a IS NULL, a",
        &["1", "2"],
    ),
    (
        "SELECT a FROM t GROUP BY a HAVING sum(b) IN (3, 7) ORDER BY a IS NULL, a",
        &["1", "3"],
    ),
    (
        "SELECT a FROM t GROUP BY a HAVING CASE WHEN count(*) > 1 THEN true ELSE false END ORDER BY a IS NULL, a",
        &["1", "2", "NULL"],
    ),
    (
        "SELECT a FROM t GROUP BY a HAVING coalesce(max(b), 0) > 1 ORDER BY a IS NULL, a",
        &["1", "2", "3"],
    ),
    (
        "SELECT a FROM t GROUP BY a HAVING a + 1 > 2 ORDER BY a",
        &["2", "3"],
    ),
    (
        "SELECT a + 1 FROM t GROUP BY a + 1 HAVING a + 1 > 2 ORDER BY 1",
        &["3", "4"],
    ),
    (
        "SELECT a FROM t GROUP BY a HAVING NOT (count(*) = 2) ORDER BY a IS NULL, a",
        &["3"],
    ),
    (
        "SELECT a FROM t GROUP BY a HAVING count(*) > 1 OR a = 3 ORDER BY a IS NULL, a",
        &["1", "2", "3", "NULL"],
    ),
    (
        "SELECT s FROM t GROUP BY s HAVING s LIKE 'x%' OR s IS NULL ORDER BY s IS NULL, s",
        &["x", "NULL"],
    ),
    (
        "SELECT a FROM t GROUP BY a HAVING max(b) - min(b) > 0 ORDER BY a IS NULL, a",
        &["1"],
    ),
    (
        "SELECT a FROM t GROUP BY a HAVING lower(cast(a as varchar)) = '1' ORDER BY a",
        &["1"],
    ),
    (
        "SELECT a, count(*) AS c FROM t GROUP BY a ORDER BY count(*) DESC, a IS NULL, a",
        &["1|2", "2|2", "NULL|2", "3|1"],
    ),
    (
        "SELECT a, count(*) AS c FROM t GROUP BY a ORDER BY c DESC, a IS NULL, a",
        &["1|2", "2|2", "NULL|2", "3|1"],
    ),
    (
        "SELECT a, max(b) AS m FROM t GROUP BY a ORDER BY max(b) IS NULL, max(b), a IS NULL, a",
        &["NULL|1", "1|2", "2|5", "3|7"],
    ),
    (
        "SELECT a FROM t GROUP BY a ORDER BY a IS NULL, a",
        &["1", "2", "3", "NULL"],
    ),
    (
        "SELECT a FROM t GROUP BY a ORDER BY a IS NULL DESC, a",
        &["NULL", "1", "2", "3"],
    ),
    (
        "SELECT a FROM t GROUP BY a ORDER BY coalesce(a, 99)",
        &["1", "2", "3", "NULL"],
    ),
    (
        "SELECT a FROM t GROUP BY a ORDER BY -coalesce(a, 99)",
        &["NULL", "3", "2", "1"],
    ),
    (
        "SELECT a FROM t GROUP BY a ORDER BY CASE WHEN a IS NULL THEN 0 ELSE a END DESC",
        &["3", "2", "1", "NULL"],
    ),
    (
        "SELECT a FROM t GROUP BY a ORDER BY count(*) * 10 - coalesce(a, 0), a IS NULL, a",
        &["3", "2", "1", "NULL"],
    ),
    (
        "SELECT a FROM t GROUP BY a ORDER BY a NULLS FIRST",
        &["NULL", "1", "2", "3"],
    ),
    (
        "SELECT a FROM t GROUP BY a ORDER BY a DESC NULLS LAST",
        &["3", "2", "1", "NULL"],
    ),
    (
        "SELECT s, count(*) FROM t GROUP BY s ORDER BY upper(s) IS NULL, upper(s)",
        &["w|1", "x|2", "y|1", "z|2", "NULL|1"],
    ),
    (
        "SELECT a, (SELECT max(id) FROM l) AS m FROM t GROUP BY a ORDER BY a IS NULL, a",
        &["1|4", "2|4", "3|4", "NULL|4"],
    ),
    (
        "SELECT a FROM t GROUP BY a HAVING count(*) > (SELECT 1) ORDER BY a IS NULL, a",
        &["1", "2", "NULL"],
    ),
    (
        "SELECT a FROM t GROUP BY a HAVING a IN (SELECT k FROM l) ORDER BY a",
        &["1", "2"],
    ),
    (
        "SELECT a, count(*) FROM t GROUP BY a HAVING a NOT IN (SELECT k FROM l WHERE k IS NOT NULL) ORDER BY a IS NULL, a",
        &["3|1"],
    ),
    (
        "SELECT a, count(*) FROM t GROUP BY a HAVING max(b) > (SELECT min(id) FROM l) ORDER BY a IS NULL, a",
        &["1|2", "2|2", "3|1"],
    ),
    (
        "SELECT id % 3, -id % 3, id % -3, 7.5 % 2, NULL % 2, '7' % 4 FROM t WHERE id = 1",
        &["1|-1|1|1.5|NULL|3"],
    ),
    (
        "SELECT id, id % 3 FROM t ORDER BY id",
        &["1|1", "2|2", "3|0", "4|1", "5|2", "6|0", "7|1"],
    ),
    (
        "SELECT min(b), max(b), count(b), sum(b), min(s), max(s) FROM t WHERE a IS NULL",
        &["1|1|1|1|x|x"],
    ),
    (
        "SELECT min(b), max(b), count(b), sum(b) FROM t WHERE id = 4",
        &["NULL|NULL|0|NULL"],
    ),
    (
        "SELECT a, min(b), max(b) FROM t GROUP BY a ORDER BY a IS NULL, a",
        &["1|1|2", "2|5|5", "3|7|7", "NULL|1|1"],
    ),
    (
        "SELECT a, min(s), max(s) FROM t GROUP BY a ORDER BY a IS NULL, a",
        &["1|x|y", "2|z|z", "3|w|w", "NULL|x|x"],
    ),
    (
        "SELECT a, count(*) FROM t GROUP BY a ORDER BY min(b) IS NULL, min(b), a IS NULL, a",
        &["1|2", "NULL|2", "2|2", "3|1"],
    ),
    (
        "SELECT l.id, count(r.id), max(r.w) FROM l LEFT JOIN r ON l.k = r.k GROUP BY l.id HAVING count(r.id) = 0 ORDER BY l.id",
        &["3|0|NULL", "4|0|NULL"],
    ),
    (
        "SELECT l.id, count(r.id) FROM l LEFT JOIN r ON l.k = r.k GROUP BY l.id HAVING max(r.w) IS NULL ORDER BY l.id",
        &["3|0", "4|0"],
    ),
    (
        "SELECT l.k, count(*) FROM l GROUP BY l.k HAVING l.k IS NULL",
        &["NULL|2"],
    ),
];

fn check_cases(engine: &SqlEngine) {
    let mut failures = Vec::new();

    for (sql, expected) in CASES {
        match engine.execute(sql) {
            Ok(out) => {
                let got: Vec<String> = out.text_rows().iter().map(|r| r.join("|")).collect();

                if got != *expected {
                    failures.push(format!("{sql}\n  want {expected:?}\n  got  {got:?}"));
                }
            }
            Err(e) => failures.push(format!("{sql}\n  error: {e}")),
        }
    }

    assert!(
        failures.is_empty(),
        "{} of {} differ:\n{}",
        failures.len(),
        CASES.len(),
        failures.join("\n")
    );
}

#[test]
fn grouped_expressions_follow_standard_sql() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    setup(&engine);
    check_cases(&engine);
}

/// The same data in stored tables, whose cells are text.
#[test]
fn grouped_expressions_over_stored_tables_follow_standard_sql() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    for sql in [
        "CREATE TABLE t (id INTEGER, a INTEGER, b INTEGER, s TEXT)",
        "INSERT INTO t VALUES (1,1,1,'x'),(2,1,2,'y'),(3,NULL,1,NULL),(4,NULL,NULL,'x'),(5,2,NULL,'z'),(6,2,5,'z'),(7,3,7,'w')",
        "CREATE TABLE l (id INTEGER, k INTEGER, v TEXT)",
        "INSERT INTO l VALUES (1,1,'a'),(2,2,'b'),(3,NULL,'c'),(4,NULL,'d')",
        "CREATE TABLE r (id INTEGER, k INTEGER, w TEXT)",
        "INSERT INTO r VALUES (1,1,'x'),(2,2,'y'),(3,NULL,'z'),(4,3,'q')",
    ] {
        engine.execute(sql).unwrap();
    }
    check_cases(&engine);
}

#[rstest::rstest]
#[case("SELECT k % 2 AS odd, count(*) FROM t GROUP BY odd ORDER BY odd", &["0 | 1", "1 | 2"])]
#[case("SELECT upper(g) AS u, sum(k) FROM t GROUP BY U ORDER BY u", &["A | 3", "B | 3"])]
#[case("SELECT k % 2 AS odd, count(*) AS n FROM t GROUP BY odd HAVING count(*) > 1", &["1 | 2"])]
// A column of the input wins over an alias of the same name.
#[case("SELECT max(k) AS g, count(*) FROM t GROUP BY g ORDER BY 1", &["2 | 2", "3 | 1"])]
#[case("SELECT k % 2 AS odd, count(*) FROM t WHERE k > 9 GROUP BY odd", &[])]
fn group_by_reads_a_select_alias(#[case] sql: &str, #[case] expected: &[&str]) {
    let store = DocumentStore::new();
    let sql = format!("WITH t(k, g) AS (VALUES (1, 'a'), (2, 'a'), (3, 'b')) {sql}");
    let rows = SqlEngine::new(&store).unwrap().execute(&sql).unwrap();
    let rows: Vec<String> = rows.text_rows().iter().map(|r| r.join(" | ")).collect();

    assert_eq!(rows, expected, "{sql}");
}

#[rstest::rstest]
#[case("SELECT count(*) AS n FROM blocks GROUP BY n")]
#[case("SELECT 1 AS one FROM blocks GROUP BY missing")]
fn group_by_rejects_other_names(#[case] sql: &str) {
    let mut store = DocumentStore::new();
    store.add_str("# a\n").unwrap();

    assert!(
        SqlEngine::new(&store).unwrap().execute(sql).is_err(),
        "{sql}"
    );
}

#[test]
fn group_by_an_alias_over_blocks() {
    let mut store = DocumentStore::new();
    store.add_str("# a\n\ntext\n\nmore\n").unwrap();
    let rows = SqlEngine::new(&store)
        .unwrap()
        .execute(
            "SELECT upper(block_type) AS kind, count(*) FROM blocks GROUP BY kind ORDER BY kind",
        )
        .unwrap();

    assert_eq!(rows.text_rows(), [["HEADING", "1"], ["PARAGRAPH", "2"]]);
}
