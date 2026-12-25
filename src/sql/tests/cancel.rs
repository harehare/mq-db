use super::*;
use crate::QueryLimits;
use crate::sql::ParsedStatement;
use crate::sql::cancel::{CancelScope, CommitScope};
use crate::sql::limits::stop;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

fn table_store() -> DocumentStore {
    let s = make_store();
    let engine = SqlEngine::new(&s).unwrap();
    for sql in [
        "CREATE TABLE t (a TEXT, v TEXT)",
        "INSERT INTO t VALUES ('1', '[1, 0]'), ('2', '[0, 1]')",
        "CREATE VIEW w AS SELECT a FROM t",
        "CREATE INDEX i ON t USING hnsw (v)",
    ] {
        engine.execute(sql).unwrap();
    }
    drop(engine);
    s
}

/// Every table, view, index and row, as text.
fn state(s: &DocumentStore) -> String {
    let engine = SqlEngine::new(s).unwrap();
    ["SHOW TABLES", "SHOW INDEXES", "SELECT * FROM t"]
        .map(|sql| format!("{:?}", engine.execute(sql).unwrap().text_rows()))
        .join("\n")
}

#[rstest]
#[case("INSERT INTO t VALUES ('3', '[1, 1]')")]
#[case("INSERT INTO t SELECT a, v FROM t")]
#[case("UPDATE t SET a = 'x'")]
#[case("UPDATE t SET a = 'x' WHERE a = 'none'")]
#[case("DELETE FROM t")]
#[case("CREATE TABLE u (a TEXT)")]
#[case("CREATE TABLE u AS SELECT * FROM t")]
#[case("CREATE VIEW u AS SELECT 1")]
#[case("CREATE INDEX j ON t USING hnsw (v)")]
#[case("DROP TABLE t")]
#[case("DROP VIEW w")]
#[case("DROP INDEX i")]
fn an_aborted_change_leaves_nothing_behind(#[case] sql: &str) {
    let s = table_store();
    let before = state(&s);

    let cancelled = SqlEngine::new(&s)
        .unwrap()
        .cancel_on(Arc::new(AtomicBool::new(true)))
        .execute(sql)
        .unwrap_err();
    assert!(cancelled.to_string().contains("cancelled"), "{cancelled}");
    assert_eq!(state(&s), before);

    let timed_out = SqlEngine::new(&s)
        .unwrap()
        .with_limits(QueryLimits {
            deadline: Some(Instant::now()),
            max_intermediate_rows: None,
        })
        .execute(sql)
        .unwrap_err();
    assert!(timed_out.is_timeout(), "{timed_out}");
    assert_eq!(state(&s), before);
}

#[test]
fn a_cancelled_statement_keeps_its_transaction_usable() {
    let s = table_store();
    let flag = Arc::new(AtomicBool::new(true));
    let engine = SqlEngine::new(&s).unwrap();
    let cancelled = SqlEngine::with_session(&s, engine.session_id)
        .unwrap()
        .cancel_on(flag);

    engine.execute("BEGIN").unwrap();
    engine.execute("DELETE FROM t WHERE a = '1'").unwrap();
    assert!(cancelled.execute("DELETE FROM t").is_err());
    assert_eq!(engine.execute("SELECT * FROM t").unwrap().rows.len(), 1);
    // Cleanup is never refused.
    cancelled.execute("ROLLBACK").unwrap();
    assert_eq!(engine.execute("SELECT * FROM t").unwrap().rows.len(), 2);
}

#[rstest]
#[case("UPDATE blocks SET content = 'x' WHERE block_type = 'heading'")]
#[case("DELETE FROM blocks WHERE block_type = 'heading'")]
#[case("INSERT INTO blocks (document_id, block_type, content) VALUES (0, 'paragraph', 'x')")]
fn an_aborted_write_back_leaves_the_file_alone(#[case] sql: &str) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("doc.md");
    std::fs::write(&path, "# Title\n\nBody\n").unwrap();
    let mut s = DocumentStore::new();
    s.add_file(&path).unwrap();
    let parsed = ParsedStatement::parse(sql).unwrap();

    let err = s
        .execute_parsed_mut_bounded(
            &parsed,
            QueryLimits::default(),
            Arc::new(AtomicBool::new(true)),
        )
        .unwrap_err();
    assert!(err.to_string().contains("cancelled"), "{err}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "# Title\n\nBody\n");

    // The flag doesn't outlive the call.
    s.execute_parsed_mut(&parsed).unwrap();
    assert_ne!(std::fs::read_to_string(&path).unwrap(), "# Title\n\nBody\n");
}

#[test]
fn an_observed_cancellation_stops_every_later_row() {
    let flag = Arc::new(AtomicBool::new(false));
    let _commit = CommitScope::enter();
    let _scope = CancelScope::enter(Arc::clone(&flag));

    assert!(!stop());
    flag.store(true, Ordering::Relaxed);
    assert!((0..1024).any(|_| stop()));
    assert!((0..1024).all(|_| stop()));
}
