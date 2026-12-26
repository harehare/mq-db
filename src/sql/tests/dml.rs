use super::*;

#[test]
fn test_sql_update_custom_table() {
    let store = people_engine_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine
        .execute("UPDATE p SET name = 'ANN', age = age + 1 WHERE id = 1")
        .unwrap();
    assert_eq!(out.text_rows(), vec![vec!["1".to_string()]]);
    let out = engine
        .execute("SELECT name, age FROM p WHERE id = 1")
        .unwrap();
    assert_eq!(
        out.text_rows(),
        vec![vec!["ANN".to_string(), "31".to_string()]]
    );
    assert_eq!(names(&store), vec!["ANN", "bob", "cy"]);
}

#[test]
fn test_sql_update_all_rows_and_swap_uses_old_values() {
    let store = people_engine_store();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE TABLE s (a TEXT, b TEXT)").unwrap();
    engine.execute("INSERT INTO s VALUES ('x', 'y')").unwrap();
    engine.execute("UPDATE s SET a = b, b = a").unwrap();
    let out = engine.execute("SELECT a, b FROM s").unwrap();
    assert_eq!(
        out.text_rows(),
        vec![vec!["y".to_string(), "x".to_string()]]
    );
}

#[test]
fn test_sql_delete_custom_table() {
    let store = people_engine_store();
    let engine = SqlEngine::new(&store).unwrap();
    let out = engine.execute("DELETE FROM p WHERE age > 28").unwrap();
    assert_eq!(out.text_rows(), vec![vec!["2".to_string()]]);
    assert_eq!(names(&store), vec!["bob"]);
    let out = engine.execute("DELETE FROM p").unwrap();
    assert_eq!(out.text_rows(), vec![vec!["1".to_string()]]);
    assert!(names(&store).is_empty());
}

#[test]
fn test_sql_update_enforces_constraints_and_leaves_table_unchanged() {
    let store = people_engine_store();
    let engine = SqlEngine::new(&store).unwrap();
    let err = engine
        .execute("UPDATE p SET name = '' WHERE id = 2")
        .unwrap_err()
        .to_string();
    assert!(err.contains("NOT NULL"), "{err}");
    let err = engine
        .execute("UPDATE p SET id = 1 WHERE id = 3")
        .unwrap_err()
        .to_string();
    assert!(err.contains("UNIQUE"), "{err}");
    assert_eq!(names(&store), vec!["ann", "bob", "cy"]);
}

#[test]
fn test_sql_update_unknown_column_and_table() {
    let store = people_engine_store();
    let engine = SqlEngine::new(&store).unwrap();
    assert!(engine.execute("UPDATE p SET nope = 1").is_err());
    assert!(engine.execute("UPDATE nope SET a = 1").is_err());
    assert!(engine.execute("DELETE FROM nope").is_err());
}

#[test]
fn test_sql_update_delete_reject_built_in_tables_without_write_back() {
    let mut store = DocumentStore::new();
    store.add_str("# A\n\nx\n").unwrap();
    let engine = SqlEngine::new(&store).unwrap();
    for sql in [
        "UPDATE blocks SET content = 'y'",
        "DELETE FROM blocks",
        "DELETE FROM documents",
    ] {
        let err = engine.execute(sql).unwrap_err().to_string();
        assert!(err.contains("built-in"), "{sql}: {err}");
    }
}

#[rstest::rstest]
#[case("UPDATE blocks SET content = 'x'", true)]
#[case("DELETE FROM blocks WHERE id = 1", true)]
#[case("INSERT INTO blocks VALUES (1)", true)]
#[case("UPDATE p SET name = 'x'", false)]
#[case("DELETE FROM p", false)]
#[case("INSERT INTO p VALUES (1)", false)]
#[case("SELECT * FROM blocks", false)]
#[case("UPDATE", false)]
fn test_statement_needs_write_back(#[case] sql: &str, #[case] expected: bool) {
    assert_eq!(
        crate::sql::statement_needs_write_back(sql),
        expected,
        "{sql}"
    );
}

#[rstest::rstest]
#[case::delete("DELETE FROM targets WHERE id IN (SELECT id FROM allowlist)")]
#[case::update("UPDATE targets SET id = 9 WHERE id IN (SELECT id FROM allowlist)")]
fn a_long_in_subquery_changes_only_equal_rows(#[case] sql: &str) {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine.execute("CREATE TABLE targets (id INTEGER)").unwrap();
    engine.execute("INSERT INTO targets VALUES (0)").unwrap();
    engine.execute("CREATE TABLE allowlist (id TEXT)").unwrap();
    let others: String = (0..31).map(|i| format!(", ('s{i}')")).collect();
    engine
        .execute(&format!("INSERT INTO allowlist VALUES ('-0'){others}"))
        .unwrap();

    engine.execute(sql).unwrap();

    let out = engine.execute("SELECT id FROM targets").unwrap();
    assert_eq!(out.text_rows(), vec![vec!["0".to_string()]]);
}
