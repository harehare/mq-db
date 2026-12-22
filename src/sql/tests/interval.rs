use super::*;

#[rstest::rstest]
#[case("'2026-01-31' + INTERVAL '1 month'", "2026-02-28")]
#[case("'2024-02-29' + INTERVAL '1 year'", "2025-02-28")]
#[case("'2026-03-01' - INTERVAL '1 day'", "2026-02-28")]
#[case("'2026-01-01' - INTERVAL 30 DAY", "2025-12-02")]
#[case("'2026-01-01' + INTERVAL '2' WEEK", "2026-01-15")]
#[case("INTERVAL '1 day' + '2026-12-31'", "2027-01-01")]
#[case("'2026-01-01' + (INTERVAL '1 day')", "2026-01-02")]
#[case("'2026-01-01' + INTERVAL '-1 days'", "2025-12-31")]
#[case("'2026-01-01' + INTERVAL '1 year 2 months 3 days'", "2027-03-04")]
#[case("'2026-01-01' - INTERVAL '1 second'", "2025-12-31 23:59:59")]
#[case("'2026-01-01 23:00:00' + INTERVAL '90 minutes'", "2026-01-02 00:30:00")]
#[case("'2026-01-01 10:00:00' + INTERVAL '1 day'", "2026-01-02 10:00:00")]
#[case("'2026-01-01' + INTERVAL '1 day' + INTERVAL '1 month'", "2026-02-02")]
#[case("'nope' + INTERVAL '1 day'", "NULL")]
#[case("NULL - INTERVAL '1 day'", "NULL")]
#[case("'2026-01-02' > '2026-01-01' + INTERVAL '12 hours'", "true")]
#[case("current_date - INTERVAL '1 day' < current_date", "true")]
fn interval_arithmetic(#[case] expr: &str, #[case] expected: &str) {
    let store = DocumentStore::new();
    let out = SqlEngine::new(&store)
        .unwrap()
        .execute(&format!("SELECT {expr}"))
        .unwrap();

    assert_eq!(out.text_rows()[0][0], expected, "{expr}");
}

#[test]
fn intervals_apply_to_columns_and_aggregates() {
    let mut store = DocumentStore::new();
    store
        .add_str("---\ndate: 2026-01-10\n---\n\n# Old\n")
        .unwrap();
    store
        .add_str("---\ndate: 2026-03-10\n---\n\n# New\n")
        .unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let run = |sql: &str| engine.execute(sql).unwrap().text_rows();

    assert_eq!(
        run("SELECT id FROM documents \
             WHERE properties->>'date' < '2026-03-10' - INTERVAL '30 days'"),
        [["0"]]
    );
    assert_eq!(
        run("SELECT max(properties->>'date') + INTERVAL '1 day' FROM documents"),
        [["2026-03-11"]]
    );
}

#[rstest::rstest]
#[case("SELECT INTERVAL '1 day'", "INTERVAL")]
#[case("SELECT INTERVAL '1 day' - '2026-01-01'", "INTERVAL")]
#[case("SELECT '2026-01-01' * INTERVAL '1 day'", "INTERVAL")]
#[case("SELECT '2026-01-01' + INTERVAL '1.5 days'", "INTERVAL")]
#[case("SELECT '2026-01-01' + INTERVAL '1 fortnight'", "INTERVAL")]
#[case("SELECT '2026-01-01' + INTERVAL '1'", "INTERVAL")]
#[case("SELECT '2026-01-01' + INTERVAL '1-2' YEAR TO MONTH", "INTERVAL")]
fn unsupported_intervals_are_errors(#[case] sql: &str, #[case] message: &str) {
    let store = DocumentStore::new();
    let error = SqlEngine::new(&store)
        .unwrap()
        .execute(sql)
        .unwrap_err()
        .to_string();

    assert!(error.contains(message), "{sql}: {error}");
}
