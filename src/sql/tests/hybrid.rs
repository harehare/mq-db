use super::*;

/// Blocks `alpha apple`, `beta`, `gamma`, `delta apple`, embedded so that
/// `[1, 0]` is nearest to `gamma`, then `beta`, then `alpha apple`.
fn store() -> DocumentStore {
    let mut store = DocumentStore::new();
    store
        .add_str("alpha apple\n\nbeta\n\ngamma\n\ndelta apple pie crust\n")
        .unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("CREATE TABLE emb (content_hash TEXT, embedding TEXT)")
        .unwrap();

    for (content, vector) in [
        ("gamma", "[1, 0]"),
        ("beta", "[0.9, 0.4]"),
        ("alpha apple", "[0.5, 0.8]"),
    ] {
        engine
            .execute(&format!(
                "INSERT INTO emb SELECT content_hash, '{vector}' FROM blocks \
                 WHERE content = '{content}'"
            ))
            .unwrap();
    }

    drop(engine);
    store
}

fn run(sql: &str) -> Result<Vec<String>, crate::MqdbError> {
    let store = store();
    let out = SqlEngine::new(&store).unwrap().execute(sql)?;
    Ok(out.text_rows().iter().map(|r| r.join(" | ")).collect())
}

#[test]
fn hybrid_search_ranks_blocks_found_by_both_searches_first() {
    let rows = run("SELECT content FROM hybrid_search('emb', 'apple', '[1, 0]', 10)").unwrap();

    assert_eq!(
        rows,
        ["alpha apple", "gamma", "beta", "delta apple pie crust"]
    );
}

#[test]
fn hybrid_search_returns_block_columns_and_score() {
    let rows = run(
        "SELECT h.id, h.block_type, h.anchor, d.id, round(h.score, 5) \
         FROM hybrid_search('emb', 'zzz', '[1, 0]', 1) h \
         JOIN documents d ON d.id = h.document_id",
    )
    .unwrap();

    assert_eq!(rows, ["2 | paragraph | ::paragraph:3 | 0 | 0.01639"]);
}

#[rstest::rstest]
#[case("hybrid_search('emb', 'a', '[1, 0]')", "usage")]
#[case("hybrid_search('emb', 'a', 'x', 1)", "JSON array")]
#[case("hybrid_search('emb', 'a', '[1, 0]', 0)", "k must be")]
#[case("hybrid_search('emb', 'a', '[1, 0, 0]', 1)", "dimensions")]
#[case("hybrid_search('nope', 'a', '[1, 0]', 1)", "unknown table")]
fn hybrid_search_rejects_bad_arguments(#[case] call: &str, #[case] message: &str) {
    let error = run(&format!("SELECT * FROM {call}"))
        .unwrap_err()
        .to_string();

    assert!(error.contains(message), "{error}");
}
