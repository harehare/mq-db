use crate::{DocumentStore, SqlEngine};

/// The same rows in a table with indexes and in one without.
fn tables(engine: &SqlEngine<'_>, ty: &str) {
    let cells = |i: usize| match i % 11 {
        0 => "NULL".to_string(),
        1 => format!("'{i}.5'"),
        2 => format!("'-{i}'"),
        3 => "''".to_string(),
        4 => format!("'0{i}'"),
        5 if ty == "TEXT" => format!("'w{i}'"),
        _ => format!("'{}'", i % 90),
    };
    let rows: Vec<String> = (0..400).map(|i| format!("({i}, {})", cells(i))).collect();

    for table in ["plain", "keyed"] {
        engine
            .execute(&format!("CREATE TABLE {table} (id INT, v {ty})"))
            .unwrap();
        engine
            .execute(&format!("INSERT INTO {table} VALUES {}", rows.join(",")))
            .unwrap();
    }

    engine.execute("CREATE INDEX keyed_v ON keyed (v)").unwrap();
}

const CONDITIONS: [&str; 16] = [
    "v < 10",
    "v <= 10",
    "v > 80",
    "v >= 80.5",
    "80 < v",
    "v < '10'",
    "v > '8'",
    "v >= 'w'",
    "v BETWEEN 20 AND 25",
    "v BETWEEN '2' AND '25'",
    "v > 20 AND v < 25 AND id > 3",
    "v > 50 AND v < '60'",
    "v > '5' AND v < 60",
    "v > 'abc' AND v < 40",
    "v < 'abc'",
    "v BETWEEN 10 AND '2'",
];

fn assert_same(engine: &SqlEngine<'_>, condition: &str) {
    let rows = |table: &str| {
        engine
            .execute(&format!("SELECT id, v FROM {table} WHERE {condition}"))
            .unwrap()
            .rows
    };
    let expected = rows("plain");

    // The first lookup after a change scans; the second uses the order.
    for _ in 0..3 {
        assert_eq!(rows("keyed"), expected, "{condition}");
    }
}

#[rstest::rstest]
#[case("TEXT")]
#[case("INT")]
#[case("REAL")]
fn a_range_lookup_finds_what_a_scan_does(#[case] ty: &str) {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    tables(&engine, ty);

    for condition in CONDITIONS {
        assert_same(&engine, condition);
    }

    for change in [
        "INSERT INTO {t} VALUES (900, '7')",
        "UPDATE {t} SET v = '22' WHERE id = 30",
        "DELETE FROM {t} WHERE id % 13 = 0",
    ] {
        for table in ["plain", "keyed"] {
            engine.execute(&change.replace("{t}", table)).unwrap();
        }

        for condition in CONDITIONS {
            assert_same(&engine, condition);
        }
    }
}

#[test]
fn explain_names_a_range_scan() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    tables(&engine, "TEXT");
    let explain = || {
        let out = engine
            .execute("EXPLAIN SELECT * FROM keyed WHERE v BETWEEN '20' AND '21'")
            .unwrap();
        out.rows.iter().map(|r| r[1].display()).collect::<String>()
    };

    explain();
    assert!(explain().contains("index range scan (v)"), "{}", explain());
}

/// Text is compared with a float after rounding, and with an integer exactly.
#[rstest::rstest]
#[case("TEXT")]
#[case("INT")]
#[case("REAL")]
fn a_range_lookup_rounds_large_numbers_as_a_scan_does(#[case] ty: &str) {
    const NUMBERS: [&str; 14] = [
        "1000000000000000100",
        "1000000000000000128",
        "1000000000000000129",
        "9007199254740991",
        "9007199254740992",
        "9007199254740993",
        "9007199254740994",
        "9223372036854775806",
        "9223372036854775807",
        "9223372036854775808",
        "-9007199254740993",
        "-9223372036854775808",
        "-9223372036854775809",
        "1.0000000000000001e18",
    ];
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    tables(&engine, ty);

    for table in ["plain", "keyed"] {
        for (i, number) in NUMBERS.iter().enumerate() {
            engine
                .execute(&format!(
                    "INSERT INTO {table} VALUES ({}, '{number}')",
                    1000 + i
                ))
                .unwrap();
        }
    }

    for number in NUMBERS {
        for bound in [number.to_string(), format!("'{number}'")] {
            for op in ["<", "<=", ">", ">="] {
                assert_same(&engine, &format!("v {op} {bound}"));
            }
        }
    }
}
