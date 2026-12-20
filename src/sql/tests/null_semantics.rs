use super::*;

// NULL follows standard SQL three-valued logic: a comparison with NULL is
// unknown, which a WHERE or ON treats as not matching. The expected rows below
// are what standard SQL gives for the same statements over the same data, run
// over views (real NULLs) and over stored tables (cells kept as text).

fn setup(engine: &SqlEngine) {
    for sql in [
        "CREATE VIEW t AS SELECT 1 AS id, 1 AS a, 1 AS b, 'x' AS s UNION ALL SELECT 2, 1, 2, 'y' UNION ALL SELECT 3, NULL, 1, NULL UNION ALL SELECT 4, NULL, NULL, 'x' UNION ALL SELECT 5, 2, NULL, 'z'",
        "CREATE VIEW l AS SELECT 1 AS id, 1 AS k, 'a' AS v UNION ALL SELECT 2, 2, 'b' UNION ALL SELECT 3, NULL, 'c' UNION ALL SELECT 4, NULL, 'd'",
        "CREATE VIEW r AS SELECT 1 AS id, 1 AS k, 'x' AS w UNION ALL SELECT 2, 2, 'y' UNION ALL SELECT 3, NULL, 'z' UNION ALL SELECT 4, 3, 'q'",
    ] {
        engine.execute(sql).unwrap();
    }
}

/// (statement, expected rows as `a|b|c` lines)
const CASES: &[(&str, &[&str])] = &[
    (
        "SELECT id, (a = b) FROM t ORDER BY id",
        &["1|true", "2|false", "3|NULL", "4|NULL", "5|NULL"],
    ),
    (
        "SELECT id, (a <> b) FROM t ORDER BY id",
        &["1|false", "2|true", "3|NULL", "4|NULL", "5|NULL"],
    ),
    (
        "SELECT id, (a != b) FROM t ORDER BY id",
        &["1|false", "2|true", "3|NULL", "4|NULL", "5|NULL"],
    ),
    (
        "SELECT id, (a < b) FROM t ORDER BY id",
        &["1|false", "2|true", "3|NULL", "4|NULL", "5|NULL"],
    ),
    (
        "SELECT id, (a <= b) FROM t ORDER BY id",
        &["1|true", "2|true", "3|NULL", "4|NULL", "5|NULL"],
    ),
    (
        "SELECT id, (a > b) FROM t ORDER BY id",
        &["1|false", "2|false", "3|NULL", "4|NULL", "5|NULL"],
    ),
    (
        "SELECT id, (a >= b) FROM t ORDER BY id",
        &["1|true", "2|false", "3|NULL", "4|NULL", "5|NULL"],
    ),
    (
        "SELECT id, (a = 1) FROM t ORDER BY id",
        &["1|true", "2|true", "3|NULL", "4|NULL", "5|false"],
    ),
    (
        "SELECT id, (a <> 1) FROM t ORDER BY id",
        &["1|false", "2|false", "3|NULL", "4|NULL", "5|true"],
    ),
    (
        "SELECT id, (1 = a) FROM t ORDER BY id",
        &["1|true", "2|true", "3|NULL", "4|NULL", "5|false"],
    ),
    (
        "SELECT id, (NULL = NULL) FROM t ORDER BY id",
        &["1|NULL", "2|NULL", "3|NULL", "4|NULL", "5|NULL"],
    ),
    (
        "SELECT id, (NULL <> NULL) FROM t ORDER BY id",
        &["1|NULL", "2|NULL", "3|NULL", "4|NULL", "5|NULL"],
    ),
    (
        "SELECT id, (NULL = 1) FROM t ORDER BY id",
        &["1|NULL", "2|NULL", "3|NULL", "4|NULL", "5|NULL"],
    ),
    (
        "SELECT id, (a = NULL) FROM t ORDER BY id",
        &["1|NULL", "2|NULL", "3|NULL", "4|NULL", "5|NULL"],
    ),
    (
        "SELECT id, (a <> NULL) FROM t ORDER BY id",
        &["1|NULL", "2|NULL", "3|NULL", "4|NULL", "5|NULL"],
    ),
    (
        "SELECT id, (s = 'x') FROM t ORDER BY id",
        &["1|true", "2|false", "3|NULL", "4|true", "5|false"],
    ),
    (
        "SELECT id, (s <> 'x') FROM t ORDER BY id",
        &["1|false", "2|true", "3|NULL", "4|false", "5|true"],
    ),
    (
        "SELECT id, (s < 'y') FROM t ORDER BY id",
        &["1|true", "2|false", "3|NULL", "4|true", "5|false"],
    ),
    (
        "SELECT id, (s >= 'y') FROM t ORDER BY id",
        &["1|false", "2|true", "3|NULL", "4|false", "5|true"],
    ),
    (
        "SELECT id, (NOT (a = 1)) FROM t ORDER BY id",
        &["1|false", "2|false", "3|NULL", "4|NULL", "5|true"],
    ),
    (
        "SELECT id, (NOT (a = b)) FROM t ORDER BY id",
        &["1|false", "2|true", "3|NULL", "4|NULL", "5|NULL"],
    ),
    (
        "SELECT id, (NOT a IS NULL) FROM t ORDER BY id",
        &["1|true", "2|true", "3|false", "4|false", "5|true"],
    ),
    (
        "SELECT id, (NOT (a <> 1)) FROM t ORDER BY id",
        &["1|true", "2|true", "3|NULL", "4|NULL", "5|false"],
    ),
    (
        "SELECT id, (a = 1 AND b = 1) FROM t ORDER BY id",
        &["1|true", "2|false", "3|NULL", "4|NULL", "5|false"],
    ),
    (
        "SELECT id, (a = 1 AND b = 2) FROM t ORDER BY id",
        &["1|false", "2|true", "3|false", "4|NULL", "5|false"],
    ),
    (
        "SELECT id, (a = 1 OR b = 1) FROM t ORDER BY id",
        &["1|true", "2|true", "3|true", "4|NULL", "5|NULL"],
    ),
    (
        "SELECT id, (a = 1 OR b = 2) FROM t ORDER BY id",
        &["1|true", "2|true", "3|NULL", "4|NULL", "5|NULL"],
    ),
    (
        "SELECT id, ((a = 1) AND (s = 'x')) FROM t ORDER BY id",
        &["1|true", "2|false", "3|NULL", "4|NULL", "5|false"],
    ),
    (
        "SELECT id, ((a = 1) OR (s = 'x')) FROM t ORDER BY id",
        &["1|true", "2|true", "3|NULL", "4|true", "5|false"],
    ),
    (
        "SELECT id, (NOT (a = 1 AND b = 1)) FROM t ORDER BY id",
        &["1|false", "2|true", "3|NULL", "4|NULL", "5|true"],
    ),
    (
        "SELECT id, (NOT (a = 1 OR b = 1)) FROM t ORDER BY id",
        &["1|false", "2|false", "3|false", "4|NULL", "5|NULL"],
    ),
    (
        "SELECT id, (a = 1 AND NULL) FROM t ORDER BY id",
        &["1|NULL", "2|NULL", "3|NULL", "4|NULL", "5|false"],
    ),
    (
        "SELECT id, (a = 1 OR NULL) FROM t ORDER BY id",
        &["1|true", "2|true", "3|NULL", "4|NULL", "5|NULL"],
    ),
    (
        "SELECT id, (NULL AND (a = 1)) FROM t ORDER BY id",
        &["1|NULL", "2|NULL", "3|NULL", "4|NULL", "5|false"],
    ),
    (
        "SELECT id, (NULL OR (a = 1)) FROM t ORDER BY id",
        &["1|true", "2|true", "3|NULL", "4|NULL", "5|NULL"],
    ),
    (
        "SELECT id, (a IN (1, 2)) FROM t ORDER BY id",
        &["1|true", "2|true", "3|NULL", "4|NULL", "5|true"],
    ),
    (
        "SELECT id, (a IN (1, NULL)) FROM t ORDER BY id",
        &["1|true", "2|true", "3|NULL", "4|NULL", "5|NULL"],
    ),
    (
        "SELECT id, (a IN (2, NULL)) FROM t ORDER BY id",
        &["1|NULL", "2|NULL", "3|NULL", "4|NULL", "5|true"],
    ),
    (
        "SELECT id, (a NOT IN (1, 2)) FROM t ORDER BY id",
        &["1|false", "2|false", "3|NULL", "4|NULL", "5|false"],
    ),
    (
        "SELECT id, (a NOT IN (1, NULL)) FROM t ORDER BY id",
        &["1|false", "2|false", "3|NULL", "4|NULL", "5|NULL"],
    ),
    (
        "SELECT id, (a NOT IN (2, NULL)) FROM t ORDER BY id",
        &["1|NULL", "2|NULL", "3|NULL", "4|NULL", "5|false"],
    ),
    (
        "SELECT id, (a IN (NULL)) FROM t ORDER BY id",
        &["1|NULL", "2|NULL", "3|NULL", "4|NULL", "5|NULL"],
    ),
    (
        "SELECT id, (a NOT IN (NULL)) FROM t ORDER BY id",
        &["1|NULL", "2|NULL", "3|NULL", "4|NULL", "5|NULL"],
    ),
    (
        "SELECT id, (NULL IN (1, 2)) FROM t ORDER BY id",
        &["1|NULL", "2|NULL", "3|NULL", "4|NULL", "5|NULL"],
    ),
    (
        "SELECT id, (NULL NOT IN (1, 2)) FROM t ORDER BY id",
        &["1|NULL", "2|NULL", "3|NULL", "4|NULL", "5|NULL"],
    ),
    (
        "SELECT id, (1 IN (a, b)) FROM t ORDER BY id",
        &["1|true", "2|true", "3|true", "4|NULL", "5|NULL"],
    ),
    (
        "SELECT id, (1 NOT IN (a, b)) FROM t ORDER BY id",
        &["1|false", "2|false", "3|false", "4|NULL", "5|NULL"],
    ),
    (
        "SELECT id, (2 IN (a, b)) FROM t ORDER BY id",
        &["1|false", "2|true", "3|NULL", "4|NULL", "5|true"],
    ),
    (
        "SELECT id, (2 NOT IN (a, b)) FROM t ORDER BY id",
        &["1|true", "2|false", "3|NULL", "4|NULL", "5|false"],
    ),
    (
        "SELECT id, (a BETWEEN 1 AND 2) FROM t ORDER BY id",
        &["1|true", "2|true", "3|NULL", "4|NULL", "5|true"],
    ),
    (
        "SELECT id, (a NOT BETWEEN 1 AND 2) FROM t ORDER BY id",
        &["1|false", "2|false", "3|NULL", "4|NULL", "5|false"],
    ),
    (
        "SELECT id, (a BETWEEN b AND 2) FROM t ORDER BY id",
        &["1|true", "2|false", "3|NULL", "4|NULL", "5|NULL"],
    ),
    (
        "SELECT id, (a BETWEEN 1 AND b) FROM t ORDER BY id",
        &["1|true", "2|true", "3|NULL", "4|NULL", "5|NULL"],
    ),
    (
        "SELECT id, (1 BETWEEN a AND b) FROM t ORDER BY id",
        &["1|true", "2|true", "3|NULL", "4|NULL", "5|false"],
    ),
    (
        "SELECT id, (NULL BETWEEN 1 AND 2) FROM t ORDER BY id",
        &["1|NULL", "2|NULL", "3|NULL", "4|NULL", "5|NULL"],
    ),
    (
        "SELECT id, (3 BETWEEN NULL AND 2) FROM t ORDER BY id",
        &["1|false", "2|false", "3|false", "4|false", "5|false"],
    ),
    (
        "SELECT id, (0 BETWEEN 1 AND NULL) FROM t ORDER BY id",
        &["1|false", "2|false", "3|false", "4|false", "5|false"],
    ),
    (
        "SELECT id, (3 NOT BETWEEN NULL AND 2) FROM t ORDER BY id",
        &["1|true", "2|true", "3|true", "4|true", "5|true"],
    ),
    (
        "SELECT id, (s LIKE 'x') FROM t ORDER BY id",
        &["1|true", "2|false", "3|NULL", "4|true", "5|false"],
    ),
    (
        "SELECT id, (s NOT LIKE 'x') FROM t ORDER BY id",
        &["1|false", "2|true", "3|NULL", "4|false", "5|true"],
    ),
    (
        "SELECT id, (s LIKE NULL) FROM t ORDER BY id",
        &["1|NULL", "2|NULL", "3|NULL", "4|NULL", "5|NULL"],
    ),
    (
        "SELECT id, (s LIKE '%') FROM t ORDER BY id",
        &["1|true", "2|true", "3|NULL", "4|true", "5|true"],
    ),
    (
        "SELECT id, (NULL LIKE 'x') FROM t ORDER BY id",
        &["1|NULL", "2|NULL", "3|NULL", "4|NULL", "5|NULL"],
    ),
    (
        "SELECT id, (s ILIKE 'X') FROM t ORDER BY id",
        &["1|true", "2|false", "3|NULL", "4|true", "5|false"],
    ),
    (
        "SELECT id, (a IS NULL) FROM t ORDER BY id",
        &["1|false", "2|false", "3|true", "4|true", "5|false"],
    ),
    (
        "SELECT id, (a IS NOT NULL) FROM t ORDER BY id",
        &["1|true", "2|true", "3|false", "4|false", "5|true"],
    ),
    (
        "SELECT id, ((a = b) IS NULL) FROM t ORDER BY id",
        &["1|false", "2|false", "3|true", "4|true", "5|true"],
    ),
    (
        "SELECT id, ((a = b) IS NOT NULL) FROM t ORDER BY id",
        &["1|true", "2|true", "3|false", "4|false", "5|false"],
    ),
    (
        "SELECT id, (a IS DISTINCT FROM b) FROM t ORDER BY id",
        &["1|false", "2|true", "3|true", "4|false", "5|true"],
    ),
    (
        "SELECT id, (a IS NOT DISTINCT FROM b) FROM t ORDER BY id",
        &["1|true", "2|false", "3|false", "4|true", "5|false"],
    ),
    (
        "SELECT id, (a IS DISTINCT FROM 1) FROM t ORDER BY id",
        &["1|false", "2|false", "3|true", "4|true", "5|true"],
    ),
    (
        "SELECT id, (a IS NOT DISTINCT FROM NULL) FROM t ORDER BY id",
        &["1|false", "2|false", "3|true", "4|true", "5|false"],
    ),
    (
        "SELECT id, (NULL IS DISTINCT FROM NULL) FROM t ORDER BY id",
        &["1|false", "2|false", "3|false", "4|false", "5|false"],
    ),
    (
        "SELECT id, (NULL IS NOT DISTINCT FROM NULL) FROM t ORDER BY id",
        &["1|true", "2|true", "3|true", "4|true", "5|true"],
    ),
    (
        "SELECT id, (CASE WHEN a = 1 THEN 'one' ELSE 'other' END) FROM t ORDER BY id",
        &["1|one", "2|one", "3|other", "4|other", "5|other"],
    ),
    (
        "SELECT id, (CASE WHEN a <> 1 THEN 'ne' ELSE 'other' END) FROM t ORDER BY id",
        &["1|other", "2|other", "3|other", "4|other", "5|ne"],
    ),
    (
        "SELECT id, (CASE WHEN NOT (a = 1) THEN 'not' ELSE 'other' END) FROM t ORDER BY id",
        &["1|other", "2|other", "3|other", "4|other", "5|not"],
    ),
    (
        "SELECT id, (CASE a WHEN 1 THEN 'one' ELSE 'other' END) FROM t ORDER BY id",
        &["1|one", "2|one", "3|other", "4|other", "5|other"],
    ),
    (
        "SELECT id, (CASE a WHEN NULL THEN 'null' ELSE 'other' END) FROM t ORDER BY id",
        &["1|other", "2|other", "3|other", "4|other", "5|other"],
    ),
    (
        "SELECT id, (CASE WHEN a IS NULL THEN 'null' WHEN a = 1 THEN 'one' END) FROM t ORDER BY id",
        &["1|one", "2|one", "3|null", "4|null", "5|NULL"],
    ),
    (
        "SELECT id, (coalesce(a = 1, false)) FROM t ORDER BY id",
        &["1|true", "2|true", "3|false", "4|false", "5|false"],
    ),
    (
        "SELECT id, (coalesce(a <> 1, true)) FROM t ORDER BY id",
        &["1|false", "2|false", "3|true", "4|true", "5|true"],
    ),
    (
        "SELECT id, (nullif(a, 1)) FROM t ORDER BY id",
        &["1|NULL", "2|NULL", "3|NULL", "4|NULL", "5|2"],
    ),
    (
        "SELECT id, (a + b) FROM t ORDER BY id",
        &["1|2", "2|3", "3|NULL", "4|NULL", "5|NULL"],
    ),
    (
        "SELECT id, (a + 1) FROM t ORDER BY id",
        &["1|2", "2|2", "3|NULL", "4|NULL", "5|3"],
    ),
    (
        "SELECT id, (-a) FROM t ORDER BY id",
        &["1|-1", "2|-1", "3|NULL", "4|NULL", "5|-2"],
    ),
    (
        "SELECT id, (CASE WHEN a = b THEN 1 ELSE 0 END) FROM t ORDER BY id",
        &["1|1", "2|0", "3|0", "4|0", "5|0"],
    ),
    ("SELECT id FROM t WHERE a = b ORDER BY id", &["1"]),
    ("SELECT id FROM t WHERE a <> b ORDER BY id", &["2"]),
    ("SELECT id FROM t WHERE a <> 1 ORDER BY id", &["5"]),
    ("SELECT id FROM t WHERE NOT (a = 1) ORDER BY id", &["5"]),
    (
        "SELECT id FROM t WHERE NOT (a <> 1) ORDER BY id",
        &["1", "2"],
    ),
    ("SELECT id FROM t WHERE a NOT IN (1, NULL) ORDER BY id", &[]),
    ("SELECT id FROM t WHERE a NOT IN (2, NULL) ORDER BY id", &[]),
    (
        "SELECT id FROM t WHERE a NOT IN (3, 4) ORDER BY id",
        &["1", "2", "5"],
    ),
    (
        "SELECT id FROM t WHERE a IN (1, NULL) ORDER BY id",
        &["1", "2"],
    ),
    (
        "SELECT id FROM t WHERE NOT (a IN (1, NULL)) ORDER BY id",
        &[],
    ),
    (
        "SELECT id FROM t WHERE a NOT BETWEEN 1 AND 1 ORDER BY id",
        &["5"],
    ),
    (
        "SELECT id FROM t WHERE s NOT LIKE 'x' ORDER BY id",
        &["2", "5"],
    ),
    (
        "SELECT id FROM t WHERE s <> 'x' OR a = 1 ORDER BY id",
        &["1", "2", "5"],
    ),
    (
        "SELECT id FROM t WHERE NOT (s = 'x' AND a = 1) ORDER BY id",
        &["2", "5"],
    ),
    (
        "SELECT id FROM t WHERE a = b OR a IS NULL ORDER BY id",
        &["1", "3", "4"],
    ),
    (
        "SELECT id FROM t WHERE (a = b) IS NOT TRUE ORDER BY id",
        &["2", "3", "4", "5"],
    ),
    ("SELECT id FROM t WHERE a < b OR b < a ORDER BY id", &["2"]),
    (
        "SELECT id FROM t WHERE a IS NOT DISTINCT FROM b ORDER BY id",
        &["1", "4"],
    ),
    (
        "SELECT l.id, r.id FROM l JOIN r ON l.k = r.k ORDER BY 1, 2",
        &["1|1", "2|2"],
    ),
    (
        "SELECT l.id, r.id FROM l LEFT JOIN r ON l.k = r.k ORDER BY 1, 2",
        &["1|1", "2|2", "3|NULL", "4|NULL"],
    ),
    (
        "SELECT l.id, r.id FROM l JOIN r ON l.k IS NOT DISTINCT FROM r.k ORDER BY 1, 2",
        &["1|1", "2|2", "3|3", "4|3"],
    ),
    (
        "SELECT l.id, r.id FROM l LEFT JOIN r ON l.k IS NOT DISTINCT FROM r.k ORDER BY 1, 2",
        &["1|1", "2|2", "3|3", "4|3"],
    ),
    (
        "SELECT l.id, r.id FROM l JOIN r ON l.k <> r.k ORDER BY 1, 2",
        &["1|2", "1|4", "2|1", "2|4"],
    ),
    (
        "SELECT l.id, r.id FROM l JOIN r ON l.k < r.k ORDER BY 1, 2",
        &["1|2", "1|4", "2|4"],
    ),
    (
        "SELECT l.id, r.id FROM l, r WHERE l.k = r.k ORDER BY 1, 2",
        &["1|1", "2|2"],
    ),
    (
        "SELECT l.id, r.id FROM l LEFT JOIN r ON l.k = r.k WHERE r.k IS NULL ORDER BY 1, 2",
        &["3|NULL", "4|NULL"],
    ),
    (
        "SELECT l.id, r.id FROM l LEFT JOIN r ON l.k = r.k WHERE r.k <> 1 ORDER BY 1, 2",
        &["2|2"],
    ),
    (
        "SELECT l.id, r.id FROM l LEFT JOIN r ON l.k = r.k AND r.w = 'x' ORDER BY 1, 2",
        &["1|1", "2|NULL", "3|NULL", "4|NULL"],
    ),
    (
        "SELECT l.id FROM l WHERE l.k IN (SELECT k FROM r) ORDER BY 1",
        &["1", "2"],
    ),
    (
        "SELECT l.id FROM l WHERE l.k NOT IN (SELECT k FROM r) ORDER BY 1",
        &[],
    ),
    (
        "SELECT l.id FROM l WHERE l.k NOT IN (SELECT k FROM r WHERE k IS NOT NULL) ORDER BY 1",
        &[],
    ),
    (
        "SELECT l.id FROM l WHERE l.k NOT IN (SELECT k FROM r WHERE w = 'none') ORDER BY 1",
        &["1", "2", "3", "4"],
    ),
    (
        "SELECT l.id FROM l WHERE l.k IN (SELECT k FROM r WHERE w = 'none') ORDER BY 1",
        &[],
    ),
    (
        "SELECT l.id FROM l WHERE l.k IN (SELECT r.k FROM r WHERE r.id = l.id) ORDER BY 1",
        &["1", "2"],
    ),
    (
        "SELECT l.id FROM l WHERE l.k NOT IN (SELECT r.k FROM r WHERE r.id = l.id) ORDER BY 1",
        &[],
    ),
    (
        "SELECT l.id FROM l WHERE l.k NOT IN (SELECT r.k FROM r WHERE r.id = l.id + 10) ORDER BY 1",
        &["1", "2", "3", "4"],
    ),
    (
        "SELECT l.id FROM l WHERE EXISTS (SELECT 1 FROM r WHERE r.k = l.k) ORDER BY 1",
        &["1", "2"],
    ),
    (
        "SELECT l.id FROM l WHERE NOT EXISTS (SELECT 1 FROM r WHERE r.k = l.k) ORDER BY 1",
        &["3", "4"],
    ),
    ("SELECT count(*) FROM t WHERE a = b", &["1"]),
    (
        "SELECT count(*), count(a), count(CASE WHEN a = 1 THEN 1 END) FROM t",
        &["5|3|2"],
    ),
    (
        "SELECT a, c FROM (SELECT a, count(*) AS c FROM t GROUP BY a) g ORDER BY a IS NULL, a",
        &["1|2", "2|1", "NULL|2"],
    ),
    (
        "SELECT DISTINCT a FROM t ORDER BY a IS NULL, a",
        &["1", "2", "NULL"],
    ),
    (
        "SELECT a FROM (SELECT a FROM t UNION SELECT b FROM t) u ORDER BY a IS NULL, a",
        &["1", "2", "NULL"],
    ),
    (
        "SELECT a FROM (SELECT a FROM t INTERSECT SELECT b FROM t) u ORDER BY a IS NULL, a",
        &["1", "2", "NULL"],
    ),
    (
        "SELECT a FROM (SELECT a FROM t EXCEPT SELECT b FROM t) u ORDER BY a IS NULL, a",
        &[],
    ),
    (
        "SELECT max(a), min(a), sum(a), avg(a) FROM t",
        &["2|1|4|1.3333333333333333"],
    ),
    (
        "SELECT id FROM t ORDER BY a IS NULL, a, id",
        &["1", "2", "5", "3", "4"],
    ),
    (
        "SELECT id FROM t ORDER BY a IS NULL, a DESC, id",
        &["5", "1", "2", "3", "4"],
    ),
    (
        "SELECT a, c FROM (SELECT a, count(*) AS c FROM t GROUP BY a HAVING a <> 1) g ORDER BY a IS NULL, a",
        &["2|1"],
    ),
    (
        "SELECT a FROM (SELECT a FROM t GROUP BY a HAVING NOT (a = 1)) g ORDER BY a IS NULL, a",
        &["2"],
    ),
    (
        "SELECT a FROM (SELECT a, count(*) AS c FROM t GROUP BY a HAVING count(*) = 2 AND a <> 0) g ORDER BY a",
        &["1"],
    ),
    (
        "SELECT count(b), count(DISTINCT b), count(*), count(1), count(NULL) FROM t",
        &["3|2|5|5|0"],
    ),
    (
        "SELECT count(s), count(a + b), count(a = b), count(NOT (a = b)) FROM t",
        &["4|2|2|2"],
    ),
    (
        "SELECT l.id, count(r.id) FROM l LEFT JOIN r ON l.k = r.k GROUP BY l.id ORDER BY l.id",
        &["1|1", "2|1", "3|0", "4|0"],
    ),
    (
        "SELECT count(r.w), count(*) FROM l LEFT JOIN r ON l.k = r.k",
        &["2|4"],
    ),
    (
        "SELECT id, count(a) OVER () FROM t ORDER BY id",
        &["1|3", "2|3", "3|3", "4|3", "5|3"],
    ),
    (
        "SELECT id FROM t WHERE a IN (3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 1) ORDER BY id",
        &["1", "2"],
    ),
    (
        "SELECT id FROM t WHERE a NOT IN (3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40) ORDER BY id",
        &["1", "2", "5"],
    ),
    (
        "SELECT id FROM t WHERE a NOT IN (3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, NULL) ORDER BY id",
        &[],
    ),
    (
        "SELECT id FROM t WHERE a IN (3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, NULL) ORDER BY id",
        &[],
    ),
    (
        "SELECT id, (a IN (3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, NULL)) FROM t ORDER BY id",
        &["1|NULL", "2|NULL", "3|NULL", "4|NULL", "5|NULL"],
    ),
    (
        "SELECT id, (a NOT IN (3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40)) FROM t ORDER BY id",
        &["1|true", "2|true", "3|NULL", "4|NULL", "5|true"],
    ),
    (
        "SELECT l.id, r.id FROM l JOIN r ON l.k + 0 = r.k ORDER BY 1, 2",
        &["1|1", "2|2"],
    ),
    (
        "SELECT l.id, r.id FROM l JOIN r ON l.k = r.k OR l.id = r.id ORDER BY 1, 2",
        &["1|1", "2|2", "3|3", "4|4"],
    ),
    (
        "SELECT l.id, r.id FROM l LEFT JOIN r ON l.k = r.k OR l.id = r.id ORDER BY 1, 2",
        &["1|1", "2|2", "3|3", "4|4"],
    ),
    (
        "SELECT l.id, r.id FROM l JOIN r ON l.k = r.k AND l.v <> r.w ORDER BY 1, 2",
        &["1|1", "2|2"],
    ),
    (
        "SELECT l.id, r.id FROM l JOIN r ON l.k = r.k WHERE l.k IS NOT NULL ORDER BY 1, 2",
        &["1|1", "2|2"],
    ),
    (
        "SELECT l.id, r.id, x.id FROM l JOIN r ON l.k = r.k JOIN l x ON x.k = r.k ORDER BY 1, 2, 3",
        &["1|1|1", "2|2|2"],
    ),
    (
        "SELECT l.id, r.id FROM l, r WHERE l.k = r.k AND r.k <> 1 ORDER BY 1, 2",
        &["2|2"],
    ),
    (
        "SELECT * FROM (SELECT l.k AS lk, r.k AS rk FROM l LEFT JOIN r ON l.k = r.k) j WHERE rk = lk ORDER BY 1",
        &["1|1", "2|2"],
    ),
    (
        "SELECT * FROM (SELECT l.k AS lk, r.k AS rk FROM l LEFT JOIN r ON l.k = r.k) j WHERE rk <> lk ORDER BY 1",
        &[],
    ),
    (
        "SELECT l.id, r.w FROM l LEFT JOIN r ON l.k = r.k WHERE r.w <> 'x' ORDER BY 1",
        &["2|y"],
    ),
    (
        "SELECT l.id, r.w FROM l LEFT JOIN r ON l.k = r.k WHERE NOT (r.w = 'x') ORDER BY 1",
        &["2|y"],
    ),
    (
        "SELECT l.id, r.w FROM l LEFT JOIN r ON l.k = r.k WHERE r.w IS DISTINCT FROM 'x' ORDER BY 1",
        &["2|y", "3|NULL", "4|NULL"],
    ),
    (
        "SELECT l.id, r.w FROM l LEFT JOIN r ON l.k = r.k WHERE r.w NOT IN ('x') ORDER BY 1",
        &["2|y"],
    ),
    (
        "SELECT l.id, r.w FROM l LEFT JOIN r ON l.k = r.k WHERE r.w NOT LIKE 'x' ORDER BY 1",
        &["2|y"],
    ),
    (
        "SELECT l.id, r.w FROM l LEFT JOIN r ON l.k = r.k WHERE r.w NOT BETWEEN 'a' AND 'x' ORDER BY 1",
        &["2|y"],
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

fn rows(engine: &SqlEngine, sql: &str) -> Vec<String> {
    let out = engine.execute(sql).unwrap();
    out.text_rows().iter().map(|r| r.join("|")).collect()
}

#[test]
fn null_safe_predicates_resolve_subqueries() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    setup(&engine);
    assert_eq!(
        rows(
            &engine,
            "SELECT id FROM t WHERE s IS DISTINCT FROM (SELECT 'x') ORDER BY id"
        ),
        ["2", "3", "5"]
    );
    assert_eq!(
        rows(
            &engine,
            "SELECT id FROM t WHERE (a = 1) IS TRUE AND s IS NOT DISTINCT FROM (SELECT 'y') ORDER BY id"
        ),
        ["2"]
    );
    // Correlated reference inside a null-safe predicate.
    assert_eq!(
        rows(
            &engine,
            "SELECT id FROM t WHERE EXISTS (SELECT 1 FROM l WHERE l.k IS NOT DISTINCT FROM t.a AND l.v = 'a') ORDER BY id"
        ),
        ["1", "2"]
    );
    engine.execute("CREATE TABLE jobs (status TEXT)").unwrap();
    engine
        .execute("INSERT INTO jobs VALUES ('done'), ('new')")
        .unwrap();
    engine
        .execute("DELETE FROM jobs WHERE status IS DISTINCT FROM (SELECT 'done')")
        .unwrap();
    assert_eq!(rows(&engine, "SELECT status FROM jobs"), ["done"]);
}

#[test]
fn ilike_and_like_honor_escape() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE TABLE files (name TEXT)").unwrap();
    engine
        .execute("INSERT INTO files VALUES ('tmp_old'), ('tmp!old'), ('TMP_x')")
        .unwrap();
    assert_eq!(
        rows(
            &engine,
            "SELECT name FROM files WHERE name ILIKE 'tmp!_%' ESCAPE '!' ORDER BY name"
        ),
        ["TMP_x", "tmp_old"]
    );
    assert_eq!(
        rows(
            &engine,
            "SELECT name FROM files WHERE name NOT ILIKE 'tmp!_%' ESCAPE '!'"
        ),
        ["tmp!old"]
    );
    assert_eq!(
        rows(
            &engine,
            "SELECT name FROM files WHERE name LIKE 'tmp!_%' ESCAPE '!' ORDER BY name"
        ),
        ["TMP_x", "tmp_old"]
    );
    engine
        .execute("DELETE FROM files WHERE name ILIKE 'tmp!_%' ESCAPE '!'")
        .unwrap();
    assert_eq!(rows(&engine, "SELECT name FROM files"), ["tmp!old"]);
}

#[test]
fn count_position_miss_does_not_panic() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    assert_eq!(rows(&engine, "SELECT count(position('abc' IN 'a'))"), ["1"]);
}

#[test]
fn having_null_safe_predicates_use_group_keys() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    setup(&engine);
    assert_eq!(
        rows(
            &engine,
            "SELECT a, count(*) FROM t GROUP BY a HAVING a IS NOT DISTINCT FROM NULL"
        ),
        ["NULL|2"]
    );
    assert_eq!(
        rows(
            &engine,
            "SELECT a, count(*) FROM t GROUP BY a HAVING a IS DISTINCT FROM NULL ORDER BY a"
        ),
        ["1|2", "2|1"]
    );
    assert_eq!(
        rows(
            &engine,
            "SELECT a FROM t GROUP BY a HAVING (count(*) > 1) IS TRUE ORDER BY a"
        ),
        ["NULL", "1"]
    );
}

#[test]
fn having_is_null_uses_group_keys() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    setup(&engine);
    assert_eq!(
        rows(
            &engine,
            "SELECT a, count(*) FROM t GROUP BY a HAVING a IS NULL"
        ),
        ["NULL|2"]
    );
    assert_eq!(
        rows(
            &engine,
            "SELECT a, count(*) FROM t GROUP BY a HAVING a IS NOT NULL ORDER BY a"
        ),
        ["1|2", "2|1"]
    );
    assert_eq!(
        rows(
            &engine,
            "SELECT a FROM t GROUP BY a HAVING (count(b) > 0) IS TRUE ORDER BY a"
        ),
        ["NULL", "1"]
    );
}

#[test]
fn min_max_skip_null() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    setup(&engine);
    assert_eq!(
        rows(
            &engine,
            "SELECT a, min(b), max(b) FROM t GROUP BY a ORDER BY a"
        ),
        ["NULL|1|1", "1|1|2", "2|NULL|NULL"]
    );
}

#[test]
fn having_reaches_function_arguments() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    setup(&engine);
    assert_eq!(
        rows(
            &engine,
            "SELECT a FROM t GROUP BY a HAVING nullif(count(b), 0) IS NOT NULL ORDER BY a"
        ),
        ["NULL", "1"]
    );
    assert_eq!(
        rows(
            &engine,
            "SELECT a FROM t GROUP BY a HAVING coalesce(a, 0) = 0"
        ),
        ["NULL"]
    );
}

#[test]
fn having_reaches_in_between_like_case_cast() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    setup(&engine);
    let q = |having: &str| {
        rows(
            &engine,
            &format!("SELECT a FROM t GROUP BY a HAVING {having} ORDER BY a"),
        )
    };
    assert_eq!(q("a IN (2, 3)"), ["2"]);
    assert_eq!(q("a NOT IN (2, 3)"), ["1"]);
    assert_eq!(q("count(*) IN (1)"), ["2"]);
    assert_eq!(q("a BETWEEN 2 AND 3"), ["2"]);
    assert_eq!(q("count(*) BETWEEN 2 AND 3"), ["NULL", "1"]);
    assert_eq!(q("cast(a AS TEXT) LIKE '2'"), ["2"]);
    assert_eq!(q("CASE WHEN a IS NULL THEN true ELSE false END"), ["NULL"]);
    assert_eq!(
        q("CASE WHEN count(*) > 1 THEN true ELSE false END"),
        ["NULL", "1"]
    );
    assert_eq!(q("cast(max(a) AS INT) = 2"), ["2"]);
}

#[test]
fn comparisons_with_null_follow_standard_sql() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    setup(&engine);
    check_cases(&engine);
}

/// The same data in stored tables, whose cells are text.
#[test]
fn comparisons_with_null_over_stored_tables_follow_standard_sql() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    for sql in [
        "CREATE TABLE t (id INTEGER, a INTEGER, b INTEGER, s TEXT)",
        "INSERT INTO t VALUES (1,1,1,'x'),(2,1,2,'y'),(3,NULL,1,NULL),(4,NULL,NULL,'x'),(5,2,NULL,'z')",
        "CREATE TABLE l (id INTEGER, k INTEGER, v TEXT)",
        "INSERT INTO l VALUES (1,1,'a'),(2,2,'b'),(3,NULL,'c'),(4,NULL,'d')",
        "CREATE TABLE r (id INTEGER, k INTEGER, w TEXT)",
        "INSERT INTO r VALUES (1,1,'x'),(2,2,'y'),(3,NULL,'z'),(4,3,'q')",
    ] {
        engine.execute(sql).unwrap();
    }
    check_cases(&engine);
}
