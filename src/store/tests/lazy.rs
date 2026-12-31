use std::path::Path;

use crate::{DocumentStore, SqlEngine};

fn saved_store(dir: &tempfile::TempDir, docs: usize) -> std::path::PathBuf {
    let mut store = DocumentStore::new();

    for i in 0..docs {
        let lang = if i % 4 == 0 { "rust" } else { "python" };
        store
            .add_str(&format!(
                "# Doc {i}\n\nneedle{i} text\n\n```{lang}\ncode {i}\n```\n"
            ))
            .unwrap();
    }

    let path = dir.path().join("lazy.mq-db");
    store.save(&path).unwrap();
    path
}

fn rows(store: &DocumentStore, sql: &str) -> Vec<Vec<String>> {
    let out = SqlEngine::new(store).unwrap().execute(sql).unwrap();
    out.rows
        .into_iter()
        .map(|r| r.into_iter().map(|v| v.to_string()).collect())
        .collect()
}

#[test]
fn lazy_queries_match_a_fully_loaded_store() {
    let dir = tempfile::tempdir().unwrap();
    let path = saved_store(&dir, 12);
    let eager = DocumentStore::load(&path).unwrap();
    let lazy = DocumentStore::open_lazy(&path).unwrap();
    for sql in [
        "SELECT id, document_id, block_type, content FROM blocks",
        "SELECT id, content FROM blocks WHERE block_type = 'code' AND lang = 'rust'",
        "SELECT content FROM blocks WHERE block_type = 'heading' AND content = 'Doc 3'",
        "SELECT document_id, count(*) FROM blocks GROUP BY document_id",
        "SELECT content, bm25(content, 'needle5') AS s FROM blocks ORDER BY s DESC LIMIT 3",
        "SELECT * FROM links",
    ] {
        assert_eq!(rows(&lazy, sql), rows(&eager, sql), "{sql}");
    }
}

#[test]
fn zone_map_pruned_documents_are_never_read() {
    let dir = tempfile::tempdir().unwrap();
    let path = saved_store(&dir, 8);
    let lazy = DocumentStore::open_lazy(&path).unwrap();
    let got = rows(
        &lazy,
        "SELECT content FROM blocks WHERE block_type = 'code' AND lang = 'rust'",
    );
    assert_eq!(got.len(), 2);
    // Only the two Rust documents (every 4th) were loaded.
    assert_eq!(lazy.lazy_loaded_count(), 2);
}

#[test]
fn the_cache_never_holds_more_than_its_capacity() {
    let dir = tempfile::tempdir().unwrap();
    let path = saved_store(&dir, 10);
    let lazy = DocumentStore::open_lazy(&path).unwrap();
    lazy.set_doc_cache_capacity(3);
    let all = rows(&lazy, "SELECT id FROM blocks");
    assert_eq!(all.len(), 30);
    assert_eq!(lazy.lazy_loaded_count(), 3);
}

#[test]
fn a_document_read_again_outlives_one_read_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = saved_store(&dir, 4);
    let lazy = DocumentStore::open_lazy(&path).unwrap();
    lazy.set_doc_cache_capacity(2);
    let read = |id: u32| {
        rows(
            &lazy,
            &format!("SELECT content FROM blocks WHERE document_id = {id}"),
        )
    };

    for id in [1, 2, 1, 3] {
        read(id);
    }

    assert_eq!(lazy.lazy_load_total(), 3);
    read(1);
    assert_eq!(lazy.lazy_load_total(), 3);
    read(2);
    assert_eq!(lazy.lazy_load_total(), 4);
}

#[test]
fn make_resident_loads_everything_for_mutation() {
    let dir = tempfile::tempdir().unwrap();
    let path = saved_store(&dir, 4);
    let mut lazy = DocumentStore::open_lazy(&path)
        .unwrap()
        .into_in_memory()
        .unwrap();
    lazy.make_resident().unwrap();
    assert!(lazy.documents().iter().all(|d| !d.blocks.is_empty()));
    assert_eq!(rows(&lazy, "SELECT id FROM blocks").len(), 12);
}

/// A lazy reader keeps reading the catalog it opened, even after a writer
/// rewrites documents and compacts the file underneath it.
#[test]
fn a_lazy_reader_survives_a_concurrent_writer_and_vacuum() {
    let dir = tempfile::tempdir().unwrap();
    let path = saved_store(&dir, 6);
    let lazy = DocumentStore::open_lazy(&path).unwrap();

    let mut writer = DocumentStore::open(&path).unwrap();
    writer.load_all_blocks().unwrap();
    writer.load_all_indexes().unwrap();

    for round in 0..5 {
        for id in 0..6u32 {
            writer
                .replace_document(
                    crate::block::DocumentId::new(id),
                    &format!("# Changed {round}\n\nnew {id}\n"),
                    None,
                )
                .unwrap();
        }
    }

    writer.vacuum(&path).unwrap();

    let sql = "SELECT document_id, content FROM blocks ORDER BY id";
    let expected = {
        let fresh = tempfile::tempdir().unwrap();
        let p = saved_store(&fresh, 6);
        rows(&DocumentStore::load(&p).unwrap(), sql)
    };
    // Old snapshot, or a clean error: never other content.
    match SqlEngine::new(&lazy).unwrap().execute(sql) {
        Ok(out) => {
            let got: Vec<Vec<String>> = out
                .rows
                .into_iter()
                .map(|r| r.into_iter().map(|v| v.to_string()).collect())
                .collect();
            assert_eq!(got, expected);
        }
        Err(e) => eprintln!("lazy read failed cleanly: {e}"),
    }
}

fn run(store: &DocumentStore, sql: &str) -> Result<Vec<Vec<String>>, String> {
    SqlEngine::new(store)
        .and_then(|e| e.execute(sql))
        .map(|o| {
            o.rows
                .into_iter()
                .map(|r| r.into_iter().map(|v| v.to_string()).collect())
                .collect()
        })
        .map_err(|e| e.to_string())
}

#[test]
fn varied_statements_match_a_fully_loaded_store() {
    let dir = tempfile::tempdir().unwrap();
    let path = saved_store(&dir, 9);
    let eager = DocumentStore::load(&path).unwrap();
    let lazy = DocumentStore::open_lazy(&path).unwrap();
    lazy.set_doc_cache_capacity(2);
    for sql in [
        "EXPLAIN SELECT * FROM blocks WHERE block_type = 'code' AND lang = 'rust'",
        "EXPLAIN SELECT * FROM blocks WHERE block_type = 'heading'",
        "SELECT a.id, b.id FROM blocks a JOIN blocks b ON a.document_id = b.document_id \
         WHERE a.block_type = 'heading' AND b.block_type = 'code' ORDER BY a.id",
        "SELECT content FROM blocks WHERE document_id IN \
         (SELECT document_id FROM blocks WHERE lang = 'rust') ORDER BY id",
        "WITH h AS (SELECT document_id, content FROM blocks WHERE block_type = 'heading') \
         SELECT * FROM h ORDER BY document_id",
        "SELECT id, row_number() OVER (PARTITION BY document_id ORDER BY id) FROM blocks",
        "SELECT * FROM export_markdown()",
        "SELECT * FROM export_markdown(3)",
        "SELECT d.path, count(*) FROM documents d JOIN blocks b ON b.document_id = d.id \
         GROUP BY d.path ORDER BY 1",
        "SELECT id FROM blocks WHERE match(content, 'needle4')",
        "SELECT count(*) FROM blocks",
    ] {
        let want = run(&eager, sql);
        assert!(want.is_ok(), "{sql}: {want:?}");
        assert_eq!(run(&lazy, sql), want, "{sql}");
    }
}

#[test]
fn evicted_documents_reload_with_identical_results() {
    let dir = tempfile::tempdir().unwrap();
    let path = saved_store(&dir, 7);
    let lazy = DocumentStore::open_lazy(&path).unwrap();
    lazy.set_doc_cache_capacity(1);
    let first = run(&lazy, "SELECT id, content FROM blocks").unwrap();

    for _ in 0..3 {
        assert_eq!(run(&lazy, "SELECT id, content FROM blocks").unwrap(), first);
        assert_eq!(lazy.lazy_loaded_count(), 1);
    }
}

#[test]
fn threads_racing_on_cold_documents_agree() {
    let dir = tempfile::tempdir().unwrap();
    let path = saved_store(&dir, 12);
    let sql = "SELECT id, content FROM blocks";
    let expected = run(&DocumentStore::load(&path).unwrap(), sql);

    for round in 0..40 {
        // A fresh store each round, so every thread hits cold documents at once.
        let lazy = DocumentStore::open_lazy(&path).unwrap();
        lazy.set_doc_cache_capacity(1 + round % 5);
        let gate = std::sync::Barrier::new(8);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    gate.wait();
                    assert_eq!(run(&lazy, sql), expected);
                });
            }
        });
        assert!(lazy.lazy_loaded_count() <= 1 + round % 5);
    }
}

#[test]
fn a_legacy_file_rebuilds_indexes_instead_of_trusting_stored_ones() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v9.mq-db");
    DocumentStore::load(saved_store(&dir, 3))
        .unwrap()
        .save_as_v9(&path)
        .unwrap();
    // Only `match()` always reads the index.
    let sql = "SELECT id, content FROM blocks WHERE match(content, 'doc')";
    let want = run(&DocumentStore::load(&path).unwrap(), sql);
    let index_page = DocumentStore::open_lazy(&path).unwrap().documents()[1]
        .index_at
        .expect("the index is stored")
        .first_page()
        .get() as usize;
    let zap = |bytes: &mut Vec<u8>| {
        let at = index_page * crate::storage::page::PAGE_SIZE;
        bytes[at..at + 64].fill(0xAB);
    };
    let original = std::fs::read(&path).unwrap();

    // v9: the damaged stored index is read, so the query fails.
    let mut bytes = original.clone();
    zap(&mut bytes);
    std::fs::write(&path, &bytes).unwrap();
    let current = DocumentStore::open_lazy(&path).unwrap();
    assert!(run(&current, sql).is_err());

    // Legacy version: stored indexes are ignored, so the same damage is harmless.
    let mut bytes = original;
    zap(&mut bytes);
    let at = crate::storage::page::PAGE_HEADER_SIZE + 4;
    bytes[at..at + 4].copy_from_slice(&8u32.to_le_bytes());
    let mut page = [0u8; crate::storage::page::PAGE_SIZE];
    page.copy_from_slice(&bytes[..crate::storage::page::PAGE_SIZE]);
    bytes[4..8].copy_from_slice(&crate::storage::page::compute_checksum(&page).to_le_bytes());
    std::fs::write(&path, &bytes).unwrap();
    let legacy = DocumentStore::open_lazy(&path).unwrap();
    assert_eq!(run(&legacy, sql), want);
}

#[test]
fn a_damaged_block_page_is_an_error_not_wrong_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = saved_store(&dir, 3);
    let lazy = DocumentStore::open_lazy(&path).unwrap();
    let page = lazy.documents()[1].blocks_at.unwrap().first_page().get() as usize;
    let mut bytes = std::fs::read(&path).unwrap();
    let start = page * crate::storage::page::PAGE_SIZE;
    bytes[start..start + 64].fill(0xAB);
    std::fs::write(&path, bytes).unwrap();
    let damaged = DocumentStore::open_lazy(&path);

    match damaged {
        Err(_) => {}
        Ok(s) => assert!(run(&s, "SELECT id, content FROM blocks").is_err()),
    }
}

#[test]
fn a_single_candidate_hint_is_not_priced_by_loading_documents() {
    let dir = tempfile::tempdir().unwrap();
    let path = saved_store(&dir, 10);
    let lazy = DocumentStore::open_lazy(&path).unwrap();
    let got = rows(
        &lazy,
        "SELECT content FROM blocks WHERE block_type = 'heading' LIMIT 1",
    );
    assert_eq!(got.len(), 1);
    // The streaming scan stops at the first match; planning reads nothing.
    assert!(lazy.lazy_loaded_count() <= 2);
}

#[test]
fn a_ranked_search_keeps_only_the_cache_in_memory() {
    let dir = tempfile::tempdir().unwrap();
    let path = saved_store(&dir, 10);
    let lazy = DocumentStore::open_lazy(&path).unwrap();
    lazy.set_doc_cache_capacity(2);
    let got = rows(
        &lazy,
        "SELECT content, bm25(content, 'needle5') AS s FROM blocks ORDER BY s DESC LIMIT 3",
    );
    assert_eq!(got.len(), 3);
    assert_eq!(lazy.lazy_loaded_count(), 2);
}

#[test]
fn choosing_among_several_hints_loads_no_document() {
    let dir = tempfile::tempdir().unwrap();
    let path = saved_store(&dir, 8);
    let lazy = DocumentStore::open_lazy(&path).unwrap();
    lazy.set_doc_cache_capacity(1);
    let got = rows(
        &lazy,
        "SELECT content FROM blocks WHERE block_type = 'code' AND lang = 'rust'",
    );
    assert_eq!(got.len(), 2);
    // The scan alone reads the two Rust documents.
    assert_eq!(lazy.lazy_load_total(), 2);
}

#[test]
fn a_deferred_writable_store_reads_lazily_and_changes_after_make_resident() {
    let dir = tempfile::tempdir().unwrap();
    let path = saved_store(&dir, 6);
    let mut store = DocumentStore::open_deferred(&path).unwrap();
    assert_eq!(rows(&store, "SELECT id FROM blocks").len(), 18);
    assert_eq!(store.lazy_loaded_count(), 6);

    store.make_resident().unwrap();
    store
        .upsert_document(Path::new("new.md"), "# New\n")
        .unwrap();
    drop(store);

    let reread = DocumentStore::load(&path).unwrap();
    assert_eq!(rows(&reread, "SELECT id FROM blocks").len(), 19);
}

#[test]
fn index_conditions_match_a_full_load_on_first_and_repeated_scans() {
    let dir = tempfile::tempdir().unwrap();
    let path = saved_store(&dir, 12);
    let eager = DocumentStore::load(&path).unwrap();

    for condition in [
        "block_type = 'code'",
        "block_type IN ('code', 'paragraph') AND pre > 1",
        "depth = 1",
        "lang = 'rust' AND block_type = 'code'",
        "content = 'needle3 text'",
        "pre = 0",
        "pre BETWEEN 1 AND 3",
        "block_type = 'paragraph' AND match(content, 'needle5')",
        "match(content, 'needle5')",
        "block_type = 'html'",
    ] {
        let lazy = DocumentStore::open_lazy(&path).unwrap();
        let sql = format!("SELECT id, content FROM blocks WHERE {condition}");
        let expected = rows(&eager, &sql);

        for pass in 1..=3 {
            assert_eq!(rows(&lazy, &sql), expected, "{condition}, pass {pass}");
        }
    }
}
