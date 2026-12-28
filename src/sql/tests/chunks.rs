use crate::{DocumentStore, SqlEngine};

const DOC: &str = "# Guide\n\n## Setup\n\nfirst\n\nsecond\n\n- a\n- b\n\n## Use\n\nthird\n";

fn chunks(args: &str) -> Vec<(String, String)> {
    let mut store = DocumentStore::new();
    store.add_str(DOC).unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute(&format!(
            "SELECT section_path, content FROM chunks({args}) ORDER BY chunk"
        ))
        .unwrap();

    (0..out.rows.len())
        .map(|i| {
            (
                out.get(i, "section_path").unwrap(),
                out.get(i, "content").unwrap(),
            )
        })
        .collect()
}

#[rstest::rstest]
#[case::by_section("", &["## Setup\n\nfirst\n\nsecond\n\n- a\n- b", "## Use\n\nthird"])]
#[case::by_size("18", &["## Setup\n\nfirst", "second\n\n- a\n- b", "## Use\n\nthird"])]
#[case::a_list_is_not_cut("1", &["## Setup", "first", "second", "- a\n- b", "## Use", "third"])]
fn cuts_at_sections_and_at_the_size(#[case] args: &str, #[case] want: &[&str]) {
    let got: Vec<String> = chunks(args).into_iter().map(|(_, c)| c).collect();

    assert_eq!(got, want);
}

#[test]
fn says_where_each_chunk_is() {
    let paths: Vec<String> = chunks("").into_iter().map(|(p, _)| p).collect();

    assert_eq!(paths, [r#"["Guide","Setup"]"#, r#"["Guide","Use"]"#]);
}

#[rstest::rstest]
#[case::zero("0")]
#[case::negative("-1")]
#[case::text("'x'")]
#[case::too_many("1, 2, 3")]
fn refuses(#[case] args: &str) {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();

    let error = engine
        .execute(&format!("SELECT * FROM chunks({args})"))
        .unwrap_err()
        .to_string();

    assert!(error.contains("max_chars"), "{error}");
}

#[rstest::rstest]
#[case::either("60", 2)]
#[case::both("200", 1)]
fn neighbouring_tables_are_cut_apart(#[case] max_chars: &str, #[case] expected: usize) {
    let table = |name: &str| format!("| {name} | value |\n| --- | --- |\n| one | two |");
    let mut store = DocumentStore::new();
    store
        .add_str(&format!("{}\n\n{}\n", table("first"), table("second")))
        .unwrap();
    let engine = SqlEngine::new(&store).unwrap();

    let out = engine
        .execute(&format!(
            "SELECT content FROM chunks({max_chars}) ORDER BY chunk"
        ))
        .unwrap();

    let got: Vec<String> = out.rows.iter().map(|r| r[0].display()).collect();
    assert_eq!(got.len(), expected, "{got:?}");
    assert_eq!(
        got.join("\n\n"),
        [table("first"), table("second")].join("\n\n")
    );
}
