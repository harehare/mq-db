//! A corrupted store file. Page checksums are recomputed after each patch, so
//! the damage reaches the decoders instead of stopping at verification.
#![no_main]

use std::sync::LazyLock;

use libfuzzer_sys::fuzz_target;
use mq_db::{DocumentStore, SqlEngine, backup, internal::page};

static BASE: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let mut store = DocumentStore::new();
    store
        .add_str("---\ntags: [a]\n---\n# H\n\ntext\n\n```rust\nfn f() {}\n```\n")
        .unwrap();
    for sql in [
        "CREATE TABLE t (a INTEGER, b TEXT)",
        "INSERT INTO t VALUES (1, 'x'), (2, NULL)",
        "CREATE VIEW v AS SELECT * FROM t",
        "CREATE TABLE e (id INTEGER, emb TEXT)",
        "INSERT INTO e VALUES (1, '[1,0]'), (2, '[0,1]')",
        "CREATE INDEX i ON e USING hnsw (emb)",
    ] {
        store.execute_sql_mut(sql).unwrap();
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("base.mq-db");
    store.save(&path).unwrap();
    std::fs::read(path).unwrap()
});

fn read_all(store: &DocumentStore) -> Vec<Result<String, String>> {
    let engine = match SqlEngine::new(store) {
        Ok(engine) => engine,
        Err(e) => return vec![Err(e.to_string())],
    };
    [
        "SELECT * FROM blocks",
        "SELECT * FROM blocks WHERE block_type = 'code'",
        "SELECT * FROM blocks WHERE match(content, 'text')",
        "SELECT * FROM v",
        "SELECT * FROM e ORDER BY vec_distance(emb, '[1,0]') LIMIT 1",
    ]
    .map(|sql| match engine.execute(sql) {
        Ok(output) => Ok(format!("{:?}", output.rows)),
        Err(e) => Err(e.to_string()),
    })
    .into()
}

fuzz_target!(|patches: Vec<(u32, Vec<u8>)>| {
    let mut db = BASE.clone();

    for (at, bytes) in patches.iter().take(16) {
        let at = *at as usize % db.len();
        let end = db.len().min(at + bytes.len().min(64));
        db[at..end].copy_from_slice(&bytes[..end - at]);
    }

    for chunk in db.chunks_exact_mut(page::PAGE_SIZE) {
        let page: &mut [u8; page::PAGE_SIZE] = chunk.try_into().unwrap();
        let sum = page::compute_checksum(page);
        page[4..8].copy_from_slice(&sum.to_le_bytes());
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.mq-db");
    std::fs::write(&path, db).unwrap();

    let report = backup::check(&path);
    let answers = DocumentStore::load(&path).map(|store| read_all(&store));
    let lazy_answers = DocumentStore::open_lazy(&path).map(|store| read_all(&store));

    // A file that passes the check must load, and read the same either way.
    if report.ok {
        assert_eq!(answers.unwrap(), lazy_answers.unwrap(), "{report:?}");
    }
});
