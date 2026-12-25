use super::*;

fn run(sql: &str) -> Vec<String> {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();

    engine.execute(sql).unwrap().text_rows().remove(0)
}

#[rstest::rstest]
#[case("exp(0)", 1.0)]
#[case("ln(exp(2))", 2.0)]
#[case("log10(1000)", 3.0)]
#[case("log2(8)", 3.0)]
#[case("pi()", std::f64::consts::PI)]
#[case("tan(0)", 0.0)]
#[case("asin(1)", std::f64::consts::FRAC_PI_2)]
#[case("acos(1)", 0.0)]
#[case("atan(1)", std::f64::consts::FRAC_PI_4)]
#[case("pow(2, 10)", 1024.0)]
#[case("ceiling(1.2)", 2.0)]
#[case("truncate(-1.8)", -1.0)]
#[case("char_length('日本語')", 3.0)]
#[case("character_length('ab')", 2.0)]
fn numeric_results(#[case] expr: &str, #[case] expected: f64) {
    let actual: f64 = run(&format!("SELECT {expr}"))[0].parse().unwrap();

    assert!((actual - expected).abs() < 1e-9, "{expr} = {actual}");
}

#[rstest::rstest]
#[case("exp(NULL)")]
#[case("ln('a')")]
#[case("log10(NULL)")]
#[case("log2('a')")]
#[case("tan(NULL)")]
#[case("asin('a')")]
#[case("acos(NULL)")]
#[case("atan('a')")]
fn numeric_functions_of_non_numbers_are_null(#[case] expr: &str) {
    assert_eq!(run(&format!("SELECT {expr}")), ["NULL"], "{expr}");
}

#[test]
fn current_date_and_time_agree_with_now() {
    let row = run("SELECT current_date, current_time, current_timestamp, now()");

    assert_eq!(row[0].len(), "2026-01-01".len());
    assert_eq!(row[1].len(), "00:00:00".len());
    assert_eq!(row[2].len(), row[3].len());
    assert!(row[2].starts_with(&row[0]) || row[3].starts_with(&row[0]));
}

#[test]
fn variance_and_standard_deviation() {
    let row = run(
        "SELECT var_pop(x), var_samp(x), variance(x), stddev_pop(x), stddev_samp(x) \
         FROM (VALUES (2), (4), (4), (4), (5), (5), (7), (9)) AS t(x)",
    );
    let actual: Vec<f64> = row.iter().map(|v| v.parse().unwrap()).collect();
    let sample = 32.0 / 7.0;
    let expected = [4.0, sample, sample, 2.0, f64::sqrt(sample)];

    for (a, e) in actual.iter().zip(expected) {
        assert!((a - e).abs() < 1e-9, "{actual:?}");
    }
}

#[rstest::rstest]
#[case("SELECT * FROM \"read_csv\"('x')")]
#[case("SELECT * FROM a.read_json('x')")]
#[case("SELECT * FROM a.\"READ_MARKDOWN\"('x')")]
#[case("SELECT 1 WHERE EXISTS (SELECT 1 FROM \"read_json\"('x'))")]
fn denied_file_access_covers_every_spelling(#[case] sql: &str) {
    let store = DocumentStore::new();
    let error = SqlEngine::new(&store)
        .unwrap()
        .deny_files()
        .execute(sql)
        .unwrap_err()
        .to_string();

    assert!(error.contains("file access is disabled"), "{error}");
}
