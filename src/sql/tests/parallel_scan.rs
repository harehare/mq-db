use crate::{DocumentStore, QueryLimits, SqlEngine};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

fn store() -> DocumentStore {
    let mut store = DocumentStore::new();

    for i in 0..60 {
        let word = ["parser", "index", "lock"][i % 3];
        store
            .add_str(&format!(
                "---\ntitle: D{i}\n---\n\n# Doc {i}\n\n## {word}\n\nThe {word} of {i}.\n\n```rust\nfn f{i}() {{}}\n```\n"
            ))
            .unwrap();
    }

    store
}

#[rstest::rstest]
#[case::count("SELECT count(*) FROM blocks WHERE content LIKE '%parser%'")]
#[case::project("SELECT id, content, anchor FROM blocks WHERE content LIKE '%e%'")]
#[case::limit("SELECT id FROM blocks WHERE content LIKE '%e%' LIMIT 5 OFFSET 7")]
#[case::distinct("SELECT DISTINCT block_type FROM blocks WHERE pre >= 0 LIMIT 3")]
#[case::top("SELECT id, content FROM blocks WHERE post > pre ORDER BY content DESC LIMIT 9")]
#[case::group(
    "SELECT block_type, count(*), min(id) FROM blocks WHERE id % 2 = 0 GROUP BY block_type"
)]
#[case::index("SELECT id, lang FROM blocks WHERE block_type = 'code' AND content LIKE '%f1%'")]
#[case::term("SELECT id FROM blocks WHERE match(content, 'lock') AND depth = 0")]
#[case::alias("SELECT b.id FROM blocks b WHERE match(b.content, 'parser') AND b.id > 3")]
#[case::zone("SELECT content FROM blocks WHERE document_id = 7 AND content LIKE '%o%'")]
#[case::regex("SELECT id FROM blocks WHERE content ~ 'f[0-9]+' ORDER BY id")]
#[case::nothing("SELECT count(*) FROM blocks WHERE content = 'absent'")]
fn a_parallel_scan_returns_what_a_serial_one_does(#[case] sql: &str) {
    let store = store();
    let serial = SqlEngine::new(&store).unwrap().with_threads(1);
    let parallel = SqlEngine::new(&store)
        .unwrap()
        .with_threads(4)
        .parallel_always();

    let expected = serial.execute(sql).unwrap();
    let got = parallel.execute(sql).unwrap();

    assert_eq!(got.columns, expected.columns);
    assert_eq!(got.rows, expected.rows);
}

#[test]
fn a_parallel_scan_says_that_it_ran_on_threads() {
    let store = store();
    let engine = SqlEngine::new(&store)
        .unwrap()
        .with_threads(4)
        .parallel_always();
    let out = engine
        .execute("EXPLAIN ANALYZE SELECT id FROM blocks WHERE content LIKE '%a%'")
        .unwrap();

    let details: Vec<_> = out.rows.iter().map(|r| r[1].display()).collect();

    assert!(
        details.iter().any(|d| d.contains("on up to 4 threads")),
        "{details:?}"
    );
}

#[rstest::rstest]
#[case::deadline(QueryLimits { deadline: Some(std::time::Instant::now()), ..Default::default() }, false)]
#[case::cancel(QueryLimits::default(), true)]
fn a_stopped_parallel_scan_fails(#[case] limits: QueryLimits, #[case] cancelled: bool) {
    let store = store();
    let engine = SqlEngine::new(&store)
        .unwrap()
        .with_threads(4)
        .parallel_always()
        .with_limits(limits)
        .cancel_on(Arc::new(AtomicBool::new(cancelled)));

    assert!(
        engine
            .execute("SELECT count(*) FROM blocks WHERE content LIKE '%a%'")
            .is_err()
    );
}

#[rstest::rstest]
#[case::limit("LIMIT 1", 1)]
#[case::offset("LIMIT 1 OFFSET 1", 2)]
#[case::zero("LIMIT 0", 0)]
fn a_scan_stops_at_the_row_that_fills_the_limit(#[case] limit: &str, #[case] calls: usize) {
    use std::sync::atomic::Ordering::Relaxed;

    let store = store();
    let called = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&called);
    let engine = SqlEngine::new(&store)
        .unwrap()
        .with_threads(1)
        .with_function("early", 1, move |args| {
            counter.fetch_add(1, Relaxed);
            crate::Value::Bool(args[0].as_i64().is_some_and(|id| id < 2))
        })
        .unwrap();

    engine
        .execute(&format!("SELECT id FROM blocks WHERE early(id) {limit}"))
        .unwrap();

    assert_eq!(called.load(Relaxed), calls);
}
