use super::*;

fn run(sql: &str) -> Vec<String> {
    let store = DocumentStore::new();

    SqlEngine::new(&store)
        .unwrap()
        .execute(sql)
        .unwrap()
        .text_rows()
        .into_iter()
        .map(|row| row.join(","))
        .collect()
}

#[rstest::rstest]
#[case("SELECT 5.0 = 5, 5 = 5.0, 5.5 = 5", "true,true,false")]
#[case(
    "SELECT 1.5 = '1.5', 1.5 > '1', 2 > '1.5', '1.5' < 2",
    "true,true,true,true"
)]
#[case("SELECT 5 IN (5.0), 5.0 IN ('5')", "true,true")]
#[case(
    "SELECT count(*) FROM (VALUES (5), (6)) a(x) JOIN (VALUES (5.0), (6.5)) b(y) ON a.x = b.y",
    "1"
)]
#[case(
    "SELECT count(*) FROM (VALUES (1.5)) a(x) JOIN (VALUES ('1.5')) b(y) ON a.x = b.y",
    "1"
)]
fn numbers_compare_by_value_across_types(#[case] sql: &str, #[case] expected: &str) {
    assert_eq!(run(sql), [expected], "{sql}");
}
