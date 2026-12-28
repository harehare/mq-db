use crate::{DocumentStore, ParsedStatement, SqlEngine, Value};

#[rstest::rstest]
#[case::int(Value::Int(-3), "integer")]
#[case::min(Value::Int(i64::MIN), "integer")]
#[case::float(Value::Float(1.5), "float")]
#[case::whole_float(Value::Float(1.0), "float")]
#[case::large_float(Value::Float(1e300), "float")]
#[case::text(Value::str("'; DROP TABLE t; --"), "text")]
#[case::bool(Value::Bool(true), "boolean")]
#[case::null(Value::Null, "null")]
fn a_parameter_keeps_its_value_and_type(#[case] value: Value, #[case] kind: &str) {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let stmt = ParsedStatement::parse("SELECT $1, typeof($1)").unwrap();
    let out = engine
        .execute_with(&stmt, std::slice::from_ref(&value))
        .unwrap();

    assert_eq!(out.rows[0][0], value);
    assert_eq!(out.rows[0][1], Value::str(kind));
}

#[test]
fn a_prepared_statement_runs_again_with_other_values() {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("CREATE TABLE t (id INT PRIMARY KEY, name TEXT)")
        .unwrap();
    let insert = ParsedStatement::parse("INSERT INTO t VALUES ($1, $2)").unwrap();
    let select = ParsedStatement::parse("SELECT name FROM t WHERE id = $1").unwrap();

    for (id, name) in [(1, "a"), (2, "b")] {
        engine
            .execute_with(&insert, &[Value::Int(id), Value::str(name)])
            .unwrap();
    }

    for (id, name) in [(2, "b"), (1, "a")] {
        let out = engine.execute_with(&select, &[Value::Int(id)]).unwrap();
        assert_eq!(out.rows, vec![vec![Value::str(name)]]);
    }
}

#[rstest::rstest]
#[case::too_few(&[])]
#[case::too_many(&[Value::Int(1), Value::Int(2)])]
#[case::nan(&[Value::Float(f64::NAN)])]
#[case::infinity(&[Value::Float(f64::INFINITY)])]
fn bad_parameters_are_refused(#[case] params: &[Value]) {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    let stmt = ParsedStatement::parse("SELECT $1").unwrap();

    assert!(engine.execute_with(&stmt, params).is_err());
}
