//! Benchmarks of a store on disk: opening it and committing to it.
//! Run with `cargo bench --bench disk`; `MQ_DB_BENCH_DOCS` sets the corpus size.
//! The OS page cache is warm, so these do not measure reads from the device.

use criterion::{Criterion, criterion_group, criterion_main};
use mq_db::{DocumentStore, SqlEngine};
use std::hint::black_box;
use std::path::Path;

#[path = "common/corpus.rs"]
mod corpus;
use corpus::doc;

const DEFAULT_DOCS: usize = 2_000;
const ROWS: usize = 20_000;

fn document_count() -> usize {
    std::env::var("MQ_DB_BENCH_DOCS").map_or(DEFAULT_DOCS, |n| {
        n.parse().expect("MQ_DB_BENCH_DOCS is a number")
    })
}

fn file_size(path: &Path) -> u64 {
    std::fs::metadata(path).unwrap().len()
}

/// Time from opening the file to the result of one query.
fn bench_open(c: &mut Criterion) {
    let count = document_count();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("docs.mq-db");
    let mut store = DocumentStore::new();

    for i in 0..count {
        store.add_str(&doc(i)).unwrap();
    }

    store.save(&path).unwrap();
    drop(store);
    eprintln!("{count} documents: {} bytes on disk", file_size(&path));

    for (name, sql) in [
        ("count_documents", "SELECT count(*) FROM documents"),
        (
            "join_one_document",
            "SELECT b.content FROM documents d JOIN blocks b ON b.document_id = d.id \
             WHERE d.title = 'Doc 7' AND b.block_type = 'heading'",
        ),
        (
            "match_all_documents",
            "SELECT count(*) FROM blocks WHERE match(content, 'parser tokio')",
        ),
    ] {
        for (mode, lazy) in [("lazy", true), ("eager", false)] {
            let run = || {
                let store = if lazy {
                    DocumentStore::open_lazy(&path)
                } else {
                    DocumentStore::load(&path)
                }
                .unwrap();
                SqlEngine::new(&store).unwrap().execute(sql).unwrap()
            };
            // An empty result would time a query that reads nothing.
            assert!(!run().rows.is_empty(), "{name}");
            c.bench_function(&format!("disk_open_{mode}_{name}"), |b| {
                b.iter(|| black_box(run()))
            });
        }
    }
}

/// One-row statements, each committed to the file.
fn bench_commit(c: &mut Criterion) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tables.mq-db");
    let memory = DocumentStore::new();
    let engine = SqlEngine::new(&memory).unwrap();

    for sql in [
        "CREATE TABLE orders (id INT PRIMARY KEY, customer INT, amount INT)".to_string(),
        format!(
            "INSERT INTO orders SELECT value, value * 7 % 2000 + 1, value * 13 % 1000 \
             FROM generate_series(1, {ROWS})"
        ),
    ] {
        engine.execute(&sql).unwrap();
    }

    drop(engine);
    memory.save(&path).unwrap();
    let mut store = DocumentStore::open(&path).unwrap();
    let update = "UPDATE orders SET amount = amount + 1 WHERE id = 12345";

    let before = file_size(&path);

    for _ in 0..100 {
        store.execute_sql_mut(update).unwrap();
    }

    eprintln!(
        "100 one-row updates: {before} -> {} bytes",
        file_size(&path)
    );
    c.bench_function("disk_commit_update_one", |b| {
        b.iter(|| black_box(store.execute_sql_mut(update).unwrap()))
    });

    let mut next = ROWS;
    c.bench_function("disk_commit_insert_one", |b| {
        b.iter(|| {
            next += 1;
            let sql = format!("INSERT INTO orders VALUES ({next}, 1, 1)");
            black_box(store.execute_sql_mut(&sql).unwrap())
        })
    });
}

criterion_group! {
    name = benches;
    config = Criterion::default().sample_size(20);
    targets = bench_open, bench_commit
}
criterion_main!(benches);
