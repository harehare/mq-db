use crate::{DocumentStore, ParsedStatement, SqlEngine, Value};

fn engine(store: &DocumentStore) -> SqlEngine<'_> {
    SqlEngine::new(store)
        .unwrap()
        .with_function("shout", 1, |args| {
            args[0]
                .as_str()
                .map_or(Value::Null, |s| Value::str(s.to_uppercase()))
        })
        .unwrap()
}

fn store() -> DocumentStore {
    let mut store = DocumentStore::new();
    store.add_str("# a\n\nb\n").unwrap();
    store
}

#[rstest::rstest]
#[case::projection("SELECT shout(content) FROM blocks ORDER BY pre", &["A", "B"])]
#[case::filter("SELECT content FROM blocks WHERE Shout(content) = 'B'", &["b"])]
#[case::grouped("SELECT shout(block_type) FROM blocks GROUP BY 1 ORDER BY 1", &["HEADING", "PARAGRAPH"])]
#[case::cte("WITH c AS (SELECT shout(content) AS s FROM blocks) SELECT s FROM c WHERE s = 'A'", &["A"])]
fn a_registered_function_is_called(#[case] sql: &str, #[case] expected: &[&str]) {
    let store = store();

    let out = engine(&store).execute(sql).unwrap();

    let got: Vec<String> = out.rows.iter().map(|r| r[0].display()).collect();
    assert_eq!(got, expected);
}

#[rstest::rstest]
#[case::arity("SELECT shout('a', 'b')")]
#[case::distinct("SELECT shout(DISTINCT 'a')")]
#[case::view("CREATE VIEW v AS SELECT shout(content) FROM blocks")]
#[case::default("CREATE TABLE t (s TEXT DEFAULT shout('a'))")]
fn other_uses_of_it_are_refused(#[case] sql: &str) {
    let store = store();

    assert!(engine(&store).execute(sql).is_err(), "{sql}");
}

#[test]
fn only_its_own_engine_can_run_it() {
    let mut store = store();
    let other = SqlEngine::new(&store).unwrap();
    let prepared = engine(&store).prepare("SELECT shout('a')").unwrap();

    assert!(ParsedStatement::parse("SELECT shout('a')").is_err());
    assert!(other.execute("SELECT shout('a')").is_err());
    assert!(other.execute_parsed(&prepared).is_err());

    let delete = engine(&store)
        .prepare("DELETE FROM blocks WHERE shout(content) = 'B'")
        .unwrap();
    assert!(store.execute_parsed_mut(&delete).is_err());
}

#[rstest::rstest]
#[case("lower")]
#[case("count")]
#[case("row_number")]
#[case("read_csv")]
#[case("two words")]
#[case("")]
fn a_taken_or_odd_name_cannot_be_registered(#[case] name: &str) {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();

    assert!(engine.with_function(name, 0, |_| Value::Null).is_err());
}

#[test]
fn a_function_of_another_arity_is_not_called() {
    let store = store();
    let prepared = engine(&store).prepare("SELECT shout('a')").unwrap();
    let other = engine(&store)
        .with_function("shout", 2, |args| args[1].clone())
        .unwrap();

    let error = other.execute_parsed(&prepared).unwrap_err().to_string();

    assert!(error.contains("takes 2 argument(s)"), "{error}");
    assert!(other.execute("SELECT shout('a', 'b')").is_ok());
}
