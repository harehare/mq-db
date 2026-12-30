use super::*;

// Expressions that read columns are compiled against the row schema; each case
// below runs one kind over a view with NULLs, once in SELECT and once in WHERE.

fn setup(engine: &SqlEngine) {
    engine
        .execute(
            "CREATE VIEW t AS \
             SELECT 1 AS id, ' xhix ' AS s, 2.5 AS n, '2024-03-15 10:30:00' AS d, TRUE AS b \
             UNION ALL SELECT 2, 'hello world', -2.5, '2023-12-01', FALSE \
             UNION ALL SELECT 3, NULL, NULL, NULL, NULL",
        )
        .unwrap();
}

/// (statement, expected rows as `a|b|c` lines)
const CASES: &[(&str, &[&str])] = &[
    (
        "SELECT id, (b IS TRUE), (b IS NOT TRUE), (b IS FALSE), (b IS NOT FALSE), \
         (b IS UNKNOWN), (b IS NOT UNKNOWN) FROM t ORDER BY id",
        &[
            "1|true|false|false|true|false|true",
            "2|false|true|true|false|false|true",
            "3|false|true|false|true|true|false",
        ],
    ),
    (
        "SELECT id FROM t WHERE b IS NOT TRUE ORDER BY id",
        &["2", "3"],
    ),
    ("SELECT id FROM t WHERE b IS UNKNOWN ORDER BY id", &["3"]),
    (
        "SELECT id, TRIM(s), TRIM('x' FROM TRIM(s)), TRIM(LEADING ' x' FROM s), \
         TRIM(TRAILING ' x' FROM s) FROM t ORDER BY id",
        &[
            "1|xhix|hi|hix | xhi",
            "2|hello world|hello world|hello world|hello world",
            "3|NULL|NULL|NULL|NULL",
        ],
    ),
    ("SELECT id FROM t WHERE TRIM(s) = 'xhix'", &["1"]),
    (
        "SELECT id, SUBSTRING(s FROM 2 FOR 3), SUBSTRING(s FROM 7), SUBSTRING(s FROM 50) \
         FROM t ORDER BY id",
        &["1|xhi||", "2|ell|world|", "3|NULL|NULL|NULL"],
    ),
    (
        "SELECT id FROM t WHERE SUBSTRING(s FROM 1 FOR 5) = 'hello'",
        &["2"],
    ),
    (
        "SELECT id, POSITION('o' IN s), POSITION('' IN s) FROM t ORDER BY id",
        &["1|0|0", "2|5|0", "3|NULL|NULL"],
    ),
    ("SELECT id FROM t WHERE POSITION('o' IN s) > 0", &["2"]),
    (
        "SELECT id, CEIL(n), FLOOR(n), CEIL(n, 0), FLOOR(n, 0) FROM t ORDER BY id",
        &["1|3|2|3|2", "2|-2|-3|-2|-3", "3|NULL|NULL|NULL|NULL"],
    ),
    ("SELECT id FROM t WHERE CEIL(n) = 3", &["1"]),
    (
        "SELECT id, EXTRACT(YEAR FROM d), EXTRACT(MONTH FROM d), EXTRACT(HOUR FROM d) \
         FROM t ORDER BY id",
        &["1|2024|3|10", "2|2023|12|0", "3|NULL|NULL|NULL"],
    ),
    ("SELECT id FROM t WHERE EXTRACT(YEAR FROM d) = 2023", &["2"]),
    (
        "SELECT id, (s ~ 'WORLD$'), (s !~ 'WORLD$'), (s ~* 'WORLD$'), (s !~* 'WORLD$'), \
         (s RLIKE 'x'), (s NOT RLIKE 'x') FROM t ORDER BY id",
        &[
            "1|false|true|false|true|true|false",
            "2|false|true|true|false|false|true",
            "3|NULL|NULL|NULL|NULL|NULL|NULL",
        ],
    ),
    // A pattern may be a number, NULL, broken, or differ by row.
    (
        "SELECT id, (id ~ 1), (s ~ NULL), (s ~ '('), (s !~ '('), (s ~ s) FROM t ORDER BY id",
        &[
            "1|true|NULL|false|true|true",
            "2|false|NULL|false|true|true",
            "3|false|NULL|NULL|NULL|NULL",
        ],
    ),
    (
        "SELECT id, id + 1, id - 3, id * n, '4' + id, s * 2, id + NULL FROM t ORDER BY id",
        &[
            "1|2|-2|2.5|5|NULL|NULL",
            "2|3|-1|-5|6|NULL|NULL",
            "3|4|0|NULL|7|NULL|NULL",
        ],
    ),
    (
        "SELECT 9223372036854775807 + id, -9223372036854775807 - id * 2 FROM t WHERE id = 1",
        &["9223372036854776000|-9223372036854776000"],
    ),
    // A missing source is NULL before the optional arguments are evaluated.
    (
        "SELECT SUBSTRING(s FROM INSTR('a', 'ab')) FROM t WHERE id = 3",
        &["NULL"],
    ),
    (
        "SELECT TRIM(LEADING SUBSTRING('x' FROM INSTR('a', 'ab')) FROM s) FROM t WHERE id = 3",
        &["NULL"],
    ),
    (
        "SELECT id, (s ILIKE '%WORLD'), (s NOT ILIKE '%WORLD') FROM t ORDER BY id",
        &["1|false|true", "2|true|false", "3|NULL|NULL"],
    ),
];

#[test]
fn compiled_expression_kinds_agree_with_standard_sql() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    setup(&engine);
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
