//! Regression benchmarks on a deterministic synthetic corpus.
//! Run with `cargo bench`; `cargo bench --no-run` just checks they build.

use criterion::{Criterion, criterion_group, criterion_main};
use mq_db::{DocumentStore, ParsedStatement, SqlEngine, Value};
use std::hint::black_box;

#[path = "common/corpus.rs"]
mod corpus;
use corpus::{doc, word};

const DOCS: usize = 2_000;

fn build_store() -> DocumentStore {
    let mut store = DocumentStore::new();

    for i in 0..DOCS {
        store.add_str(&doc(i)).unwrap();
    }

    store
}

fn bench(c: &mut Criterion) {
    let docs: Vec<String> = (0..DOCS).map(doc).collect();
    c.bench_function("index_2k_docs", |b| {
        b.iter(|| {
            let mut store = DocumentStore::new();

            for d in &docs {
                store.add_str(d).unwrap();
            }

            black_box(store)
        })
    });

    let store = build_store();
    let engine = SqlEngine::new(&store).unwrap();
    let queries = [
        ("sql_count", "SELECT count(*) FROM blocks"),
        (
            "sql_group_by",
            "SELECT block_type, count(*) FROM blocks GROUP BY block_type",
        ),
        (
            "sql_fts_match",
            "SELECT count(*) FROM blocks WHERE match(content, 'parser tokio')",
        ),
        (
            "sql_bm25_top5",
            "SELECT content FROM blocks WHERE match(content, 'parser tokio') \
             ORDER BY bm25(content, 'parser tokio') DESC LIMIT 5",
        ),
        (
            "sql_under_subquery",
            "SELECT count(*) FROM blocks b \
             WHERE b.document_id = (SELECT document_id FROM blocks WHERE block_type = 'heading' AND content = 'Document 1000') \
             AND under(b.pre, b.post, \
               (SELECT pre FROM blocks WHERE block_type = 'heading' AND content = 'Document 1000'), \
               (SELECT post FROM blocks WHERE block_type = 'heading' AND content = 'Document 1000'))",
        ),
        (
            "sql_in_subquery",
            "SELECT count(*) FROM blocks \
             WHERE document_id IN (SELECT document_id FROM blocks WHERE content = 'Section 3 parser')",
        ),
        (
            "sql_scan_filter_project",
            "SELECT content FROM blocks WHERE block_type = 'paragraph'",
        ),
        (
            "sql_scan_like_count",
            "SELECT count(*) FROM blocks WHERE content LIKE '%parser%index%'",
        ),
        (
            "sql_scan_regex_count",
            "SELECT count(*) FROM blocks WHERE content ~ 'tokio (lock|page)'",
        ),
        (
            "sql_scan_cheap_count",
            "SELECT count(*) FROM blocks WHERE post - pre > 3",
        ),
        (
            "sql_scan_func_count",
            "SELECT count(*) FROM blocks WHERE length(content) > 100",
        ),
        (
            "sql_scan_between_text",
            "SELECT count(*) FROM blocks WHERE content BETWEEN 'a' AND 'm'",
        ),
        (
            "sql_order_limit",
            "SELECT content FROM blocks WHERE block_type = 'paragraph' ORDER BY pre DESC LIMIT 10",
        ),
        (
            "sql_join_nonequi",
            "SELECT count(*) FROM documents a JOIN documents b ON a.id < b.id AND b.id < 60 AND a.id < 400",
        ),
        (
            "sql_left_join_equi",
            "SELECT count(*) FROM blocks b LEFT JOIN documents d ON d.id = b.document_id AND d.id % 2 = 0",
        ),
        (
            "sql_cte_filter",
            "WITH p AS (SELECT id, content FROM blocks WHERE block_type = 'paragraph') \
             SELECT count(*) FROM p WHERE id % 7 = 0",
        ),
        (
            "sql_derived_filter",
            "SELECT count(*) FROM (SELECT id, content FROM blocks WHERE block_type = 'paragraph') p \
             WHERE id % 7 = 0",
        ),
        (
            "sql_group_by_many",
            "SELECT id, count(*) FROM blocks GROUP BY id",
        ),
        (
            "sql_join_count",
            "SELECT count(*) FROM blocks b JOIN documents d ON d.id = b.document_id",
        ),
        (
            "sql_join_top",
            "SELECT d.path, b.content FROM blocks b JOIN documents d ON d.id = b.document_id \
             ORDER BY b.content LIMIT 10",
        ),
        (
            "sql_join_documents",
            "SELECT d.path, count(*) FROM blocks b JOIN documents d ON d.id = b.document_id \
             GROUP BY d.path LIMIT 3",
        ),
        (
            "sql_join_filtered",
            "SELECT d.path, b.content FROM blocks b JOIN documents d ON d.id = b.document_id \
             WHERE b.block_type = 'code' AND b.lang = 'rust'",
        ),
        (
            "sql_join_key_constant",
            "SELECT b.content FROM blocks b JOIN documents d ON d.id = b.document_id \
             WHERE d.id = 7 AND b.block_type = 'heading'",
        ),
        (
            "sql_join_filtered_both",
            "SELECT b.content FROM documents d JOIN blocks b ON b.document_id = d.id \
             WHERE d.title = 'Doc 7' AND b.block_type = 'heading'",
        ),
    ];
    for (name, sql) in queries {
        c.bench_function(name, |b| b.iter(|| black_box(engine.execute(sql).unwrap())));
    }
}

/// One row by key, parsed every time or prepared once.
fn bench_point_lookup(c: &mut Criterion) {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();

    for sql in [
        "CREATE TABLE t (id INT PRIMARY KEY, name TEXT)",
        "INSERT INTO t SELECT value, 'n' || value FROM generate_series(1, 10000)",
    ] {
        engine.execute(sql).unwrap();
    }

    let stmt = ParsedStatement::parse("SELECT name FROM t WHERE id = $1").unwrap();
    c.bench_function("point_lookup_parsed", |b| {
        b.iter(|| {
            black_box(
                engine
                    .execute("SELECT name FROM t WHERE id = 5000")
                    .unwrap(),
            )
        })
    });
    c.bench_function("point_lookup_prepared", |b| {
        b.iter(|| black_box(engine.execute_with(&stmt, &[Value::Int(5000)]).unwrap()))
    });
}

/// 10k clustered 128-d vectors (like real text embeddings, unlike uniform
/// noise), as a table of JSON arrays.
fn vector_store(indexed: bool) -> (DocumentStore, String) {
    const N: usize = 10_000;
    const D: usize = 128;
    const CENTERS: usize = 100;
    let mut seed = 42u64;
    let mut gauss = move || {
        // Sum of uniforms: close enough to a bell curve for a benchmark.
        let mut next = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 40) as f32 / (1u64 << 24) as f32 - 0.5
        };
        (0..6).map(|_| next()).sum::<f32>()
    };
    let centers: Vec<Vec<f32>> = (0..CENTERS)
        .map(|_| (0..D).map(|_| gauss()).collect())
        .collect();
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();
    engine
        .execute("CREATE TABLE emb (id TEXT, v TEXT)")
        .unwrap();
    let mut query = String::new();

    for chunk in (0..N).collect::<Vec<_>>().chunks(1000) {
        let rows: Vec<String> = chunk
            .iter()
            .map(|&i| {
                let c = &centers[i % CENTERS];
                let v: Vec<String> = c
                    .iter()
                    .map(|x| format!("{:.4}", x + 0.1 * gauss()))
                    .collect();
                if i == 5000 {
                    query = format!("[{}]", v.join(","));
                }

                format!("('{i}', '[{}]')", v.join(","))
            })
            .collect();
        engine
            .execute(&format!("INSERT INTO emb VALUES {}", rows.join(",")))
            .unwrap();
    }

    if indexed {
        engine
            .execute("CREATE INDEX emb_hnsw ON emb USING hnsw (v)")
            .unwrap();
    }

    drop(engine);
    (store, query)
}

fn bench_vectors(c: &mut Criterion) {
    let (exact_store, query) = vector_store(false);
    let (indexed_store, _) = vector_store(true);
    let sql = format!("SELECT id FROM vector_search('emb', 'v', '{query}', 10)");
    let exact = SqlEngine::new(&exact_store).unwrap();
    let indexed = SqlEngine::new(&indexed_store).unwrap();
    assert_eq!(
        exact.execute(&sql).unwrap().rows[0],
        indexed.execute(&sql).unwrap().rows[0]
    );
    c.bench_function("vector_search_exact_10k", |b| {
        b.iter(|| black_box(exact.execute(&sql).unwrap()))
    });
    c.bench_function("vector_search_hnsw_10k", |b| {
        b.iter(|| black_box(indexed.execute(&sql).unwrap()))
    });
}

/// Ranking in a store that stays open, with about as many distinct words as prose has.
fn bench_ranking(c: &mut Criterion) {
    let mut store = DocumentStore::new();

    for i in 0..DOCS {
        let mut seed = i as u64 + 1;
        let mut text = format!("# Document {i}\n");

        for _ in 0..10 {
            let words: Vec<String> = (0..30)
                .map(|_| {
                    let common = word(&mut seed);
                    // Low numbers come up often, high ones rarely.
                    let at = (seed >> 33) as f64 / f64::from(1u32 << 31);
                    format!("{common}{}", (at * at * at * 2_000.0) as u32)
                })
                .collect();
            text.push_str(&format!("\n{}\n", words.join(" ")));
        }
        store.add_str(&text).unwrap();
    }

    store.load_all_indexes().unwrap();

    for (name, filter) in [
        ("bm25_matches", "WHERE match(content, 'parser7')"),
        ("bm25_all_blocks", ""),
    ] {
        let sql = format!(
            "SELECT content FROM blocks {filter} ORDER BY bm25(content, 'parser7') DESC LIMIT 10"
        );
        c.bench_function(name, |b| {
            b.iter(|| {
                let engine = SqlEngine::new(&store).unwrap();
                black_box(engine.execute(&sql).unwrap())
            })
        });
    }
}

/// 20k orders of 2k customers in tables made with SQL.
fn table_store() -> DocumentStore {
    let store = DocumentStore::new();
    let engine = SqlEngine::new(&store).unwrap();

    for sql in [
        "CREATE TABLE customers (id INT PRIMARY KEY, name TEXT, region TEXT)",
        "INSERT INTO customers SELECT value, 'customer ' || value, 'region ' || (value % 10) \
         FROM generate_series(1, 2000)",
        "CREATE TABLE orders (id INT PRIMARY KEY, customer INT, amount INT, state TEXT)",
        "INSERT INTO orders SELECT value, value * 7 % 2000 + 1, value * 13 % 1000, \
         'state ' || (value % 5) FROM generate_series(1, 20000)",
        "CREATE INDEX orders_customer ON orders (customer)",
    ] {
        engine.execute(sql).unwrap();
    }

    drop(engine);
    store
}

fn bench_tables(c: &mut Criterion) {
    let store = table_store();
    let engine = SqlEngine::new(&store).unwrap();
    let count = engine.execute("SELECT count(*) FROM orders").unwrap();
    assert_eq!(count.text_rows(), [["20000"]]);

    for (name, sql) in [
        (
            "table_join_group",
            "SELECT c.region, count(*), sum(o.amount) FROM orders o \
             JOIN customers c ON c.id = o.customer GROUP BY c.region",
        ),
        (
            "table_group_by",
            "SELECT customer, sum(amount), max(amount) FROM orders GROUP BY customer",
        ),
        (
            "table_window",
            "SELECT id, sum(amount) OVER (PARTITION BY customer ORDER BY id) FROM orders",
        ),
        (
            "table_order_by",
            "SELECT id FROM orders ORDER BY amount, id LIMIT 10",
        ),
        (
            "table_distinct",
            "SELECT DISTINCT customer, state FROM orders",
        ),
        (
            "table_key_lookup",
            "SELECT amount FROM orders WHERE id = 12345",
        ),
        (
            "table_index_lookup",
            "SELECT amount FROM orders WHERE customer = 1234",
        ),
        (
            "table_range_index",
            "SELECT amount FROM orders WHERE customer BETWEEN 1000 AND 1005",
        ),
        (
            "table_range_scan",
            "SELECT amount FROM orders WHERE customer + 0 BETWEEN 1000 AND 1005",
        ),
        (
            "table_filter",
            "SELECT count(*) FROM orders WHERE amount > 500 AND state = 'state 3'",
        ),
        (
            "table_update_one",
            "UPDATE orders SET amount = amount + 1 WHERE id = 12345",
        ),
        (
            "table_upsert_one",
            "INSERT INTO orders VALUES (12345, 1, 1, 'x') \
             ON CONFLICT (id) DO UPDATE SET amount = excluded.amount",
        ),
    ] {
        c.bench_function(name, |b| b.iter(|| black_box(engine.execute(sql).unwrap())));
    }
}

criterion_group! {
    name = benches;
    config = Criterion::default().sample_size(20);
    targets = bench, bench_vectors, bench_ranking, bench_tables, bench_point_lookup
}
criterion_main!(benches);
