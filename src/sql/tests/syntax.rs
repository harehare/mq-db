use super::*;

/// Two documents with the headings `# B`, `## A`, `## C` and `# D`.
fn run(sql: &str) -> Vec<String> {
    let mut store = DocumentStore::new();
    store.add_str("# B\n\n## A\n\n## C\n").unwrap();
    store.add_str("# D\n").unwrap();
    SqlEngine::new(&store)
        .unwrap()
        .execute(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .text_rows()
        .iter()
        .map(|r| r.join(" | "))
        .collect()
}

#[rstest::rstest]
#[case("string_agg(content, '' ORDER BY content)", "ABCD")]
#[case("string_agg(content, '' ORDER BY content DESC)", "DCBA")]
#[case("group_concat(content, '' ORDER BY depth DESC, content)", "ACBD")]
#[case("array_agg(content ORDER BY id DESC)", "[\"D\",\"C\",\"A\",\"B\"]")]
#[case("json_agg(DISTINCT depth ORDER BY depth DESC)", "[2,1]")]
#[case(
    "json_object_agg(content, depth ORDER BY content)",
    "{\"A\":2,\"B\":1,\"C\":2,\"D\":1}"
)]
#[case(
    "string_agg(content, '' ORDER BY content) FILTER (WHERE depth = 2)",
    "AC"
)]
fn aggregates_take_their_input_in_order(#[case] call: &str, #[case] expected: &str) {
    assert_eq!(
        run(&format!("SELECT {call} FROM blocks")),
        [expected],
        "{call}"
    );
}

#[test]
fn ordered_aggregates_work_per_group_and_in_having() {
    assert_eq!(
        run(
            "SELECT document_id, string_agg(content, '>' ORDER BY content) FROM blocks \
             GROUP BY document_id HAVING string_agg(content, '' ORDER BY content) <> 'D' \
             ORDER BY document_id"
        ),
        ["0 | A>B>C"]
    );
}

#[rstest::rstest]
#[case(
    "SELECT DISTINCT ON (document_id) document_id, content FROM blocks \
     ORDER BY document_id, content",
    &["0 | A", "1 | D"]
)]
#[case(
    "SELECT DISTINCT ON (document_id) content FROM blocks",
    &["B", "D"]
)]
#[case(
    "SELECT DISTINCT ON (d) depth AS d, content FROM blocks ORDER BY d DESC, content DESC",
    &["2 | C", "1 | D"]
)]
#[case(
    "SELECT DISTINCT ON (depth, document_id) content FROM blocks \
     ORDER BY depth, document_id, id LIMIT 2 OFFSET 1",
    &["D", "A"]
)]
#[case(
    "SELECT DISTINCT ON (b.document_id) d.id, b.content FROM blocks b \
     JOIN documents d ON d.id = b.document_id ORDER BY b.document_id, b.id DESC LIMIT 5",
    &["0 | C", "1 | D"]
)]
#[case(
    "SELECT DISTINCT ON (depth) content, row_number() OVER (ORDER BY id) FROM blocks \
     ORDER BY depth, id",
    &["B | 1", "A | 2"]
)]
fn distinct_on_keeps_the_first_row_of_each_key(#[case] sql: &str, #[case] expected: &[&str]) {
    assert_eq!(run(sql), expected, "{sql}");
}

#[rstest::rstest]
#[case("SELECT DISTINCT ON (id) count(*) FROM blocks", "DISTINCT ON")]
#[case("SELECT DISTINCT ON (id) id FROM blocks GROUP BY id", "DISTINCT ON")]
#[case("SELECT sum(id ORDER BY id) FROM blocks", "ORDER BY")]
#[case("SELECT lower(content ORDER BY id) FROM blocks", "ORDER BY")]
#[case("SELECT array_agg(id ORDER BY id LIMIT 1) FROM blocks", "ORDER BY")]
fn unsupported_forms_stay_errors(#[case] sql: &str, #[case] message: &str) {
    let store = DocumentStore::new();
    let error = SqlEngine::new(&store)
        .unwrap()
        .execute(sql)
        .unwrap_err()
        .to_string();

    assert!(error.contains(message), "{sql}: {error}");
}
