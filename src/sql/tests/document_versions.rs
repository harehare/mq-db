use super::*;
use std::sync::Arc;

fn rows(store: &DocumentStore, session: u64, sql: &str) -> Vec<Vec<String>> {
    SqlEngine::with_session(store, session)
        .unwrap()
        .execute(sql)
        .unwrap()
        .text_rows()
}

/// Everything a session can learn about documents.
fn view(store: &DocumentStore, session: u64) -> Vec<Vec<Vec<String>>> {
    [
        "SELECT content FROM blocks ORDER BY document_id, pre",
        "SELECT count(*) FROM blocks",
        "SELECT * FROM documents",
        "SELECT url, target_document_id, target_anchor FROM links",
        "SELECT content FROM blocks WHERE match(content, 'new')",
        "SELECT content, bm25(content, 'old') FROM blocks ORDER BY 2 DESC, 1",
        "SELECT content FROM blocks WHERE block_type = 'heading'",
        "SELECT * FROM export_markdown()",
    ]
    .map(|sql| rows(store, session, sql))
    .to_vec()
}

fn two_files(dir: &tempfile::TempDir) -> std::path::PathBuf {
    let a = write_md(
        dir,
        "a.md",
        "# Old title\n\nold text, see [b](b.md#other)\n",
    );
    let b = write_md(dir, "b.md", "# Other\n\nold words\n");
    let mut store = DocumentStore::new();
    store.reindex_paths(&[a, b], false).unwrap();
    let path = dir.path().join("store.mq-db");
    store.save(&path).unwrap();
    path
}

const CHANGES: [&str; 3] = [
    "UPDATE blocks SET content = 'New title' WHERE content = 'Old title'",
    "DELETE FROM blocks WHERE content = 'old words'",
    "INSERT INTO blocks (document_id, block_type, content) VALUES (1, 'paragraph', 'new words')",
];

#[rstest::rstest]
fn changed_documents_are_seen_by_others_once_committed(
    #[values("COMMIT", "ROLLBACK")] end: &str,
    #[values(true, false)] indexes_cached: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let path = two_files(&dir);
    let mut store = DocumentStore::open(&path).unwrap();
    store.load_all_blocks().unwrap();

    if indexes_cached {
        store.load_all_indexes().unwrap();
    }

    let other = DocumentStore::new_session_id();
    let before = view(&store, other);

    store.execute_sql_mut("BEGIN").unwrap();

    for sql in CHANGES {
        store.execute_sql_mut(sql).unwrap();
        assert_eq!(view(&store, other), before, "{sql}");
    }

    let after = view(&store, store.write_session);
    assert!(
        before
            .iter()
            .zip(&after)
            .all(|(b, a)| b != a || b.len() == 1)
    );
    assert_eq!(after[4].len(), 2);

    let copy = dir.path().join("copy.mq-db");
    store.save(&copy).unwrap();
    let copy = DocumentStore::load(&copy).unwrap();
    assert_eq!(view(&copy, other), before);
    assert_eq!(copy.verified_file_contents().len(), 2);
    assert_eq!(view(&store.next_version(), other), before);

    store.execute_sql_mut(end).unwrap();
    let want = if end == "COMMIT" { &after } else { &before };
    assert_eq!(&view(&store, other), want);
    drop(store);
    assert_eq!(&view(&DocumentStore::load(&path).unwrap(), other), want);
}

#[test]
fn rolling_back_to_a_savepoint_is_invisible_to_others() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = DocumentStore::load(two_files(&dir))
        .unwrap()
        .into_in_memory()
        .unwrap();
    let other = DocumentStore::new_session_id();
    let before = view(&store, other);

    store.execute_sql_mut("BEGIN").unwrap();
    store.execute_sql_mut(CHANGES[0]).unwrap();
    let at_savepoint = view(&store, store.write_session);
    store.execute_sql_mut("SAVEPOINT s").unwrap();
    store.execute_sql_mut(CHANGES[1]).unwrap();
    store.execute_sql_mut("ROLLBACK TO s").unwrap();
    assert_eq!(view(&store, other), before);
    assert_eq!(view(&store, store.write_session), at_savepoint);

    store.execute_sql_mut("COMMIT").unwrap();
    assert_eq!(view(&store, other), at_savepoint);
}

#[rstest::rstest]
#[case::resident(false)]
#[case::lazy(true)]
fn a_read_only_transaction_keeps_the_documents_it_began_with(#[case] lazy: bool) {
    let dir = tempfile::tempdir().unwrap();
    let path = two_files(&dir);
    let mut store = if lazy {
        DocumentStore::open_deferred(&path).unwrap()
    } else {
        DocumentStore::load(&path)
            .unwrap()
            .into_in_memory()
            .unwrap()
    };
    let reader = DocumentStore::new_session_id();
    let other = DocumentStore::new_session_id();
    let before = view(&store, reader);
    rows(&store, reader, "BEGIN READ ONLY");

    for sql in CHANGES {
        store.execute_sql_mut(sql).unwrap();
    }
    store.add_str("# new document").unwrap();
    assert_eq!(view(&store, reader), before);
    assert_ne!(view(&store, other), before);

    store.execute_sql_mut("BEGIN").unwrap();
    store
        .execute_sql_mut("DELETE FROM blocks WHERE content = 'new words'")
        .unwrap();
    assert_eq!(view(&store, reader), before);
    store.execute_sql_mut("COMMIT").unwrap();

    rows(&store, reader, "COMMIT");
    assert_eq!(view(&store, reader), view(&store, other));
}

#[rstest::rstest]
fn an_engine_reads_current_documents_once_its_transaction_has_ended(
    #[values("COMMIT", "ROLLBACK")] end: &str,
    #[values(false, true)] lazy: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let path = two_files(&dir);
    let mut store = if lazy {
        DocumentStore::open_deferred(&path).unwrap()
    } else {
        DocumentStore::load(&path)
            .unwrap()
            .into_in_memory()
            .unwrap()
    };
    let reader = DocumentStore::new_session_id();
    rows(&store, reader, "BEGIN READ ONLY");
    store.execute_sql_mut(CHANGES[0]).unwrap();

    let titles = "SELECT content FROM blocks WHERE block_type = 'heading' ORDER BY document_id";
    let matching = "SELECT content FROM blocks WHERE match(content, 'title')";
    let engine = SqlEngine::with_session(&store, reader).unwrap();
    let read = |sql: &str| engine.execute(sql).unwrap().text_rows();
    assert_eq!(read(titles), [["Old title"], ["Other"]]);

    read(end);
    assert_eq!(read(titles), [["New title"], ["Other"]]);
    assert_eq!(read(matching), [["New title"]]);
}

#[test]
fn blocks_loaded_during_a_transaction_reach_every_version() {
    let dir = tempfile::tempdir().unwrap();
    let path = two_files(&dir);
    let want = view(&DocumentStore::load(&path).unwrap(), 0);
    let mut store = DocumentStore::open(&path).unwrap();
    let [reader, writer, other] = std::array::from_fn(|_| DocumentStore::new_session_id());
    rows(&store, reader, "BEGIN READ ONLY");
    rows(&store, writer, "BEGIN");
    store.load_all_blocks().unwrap();

    for session in [reader, writer, other] {
        assert_eq!(view(&store, session), want);
    }
}

#[test]
fn versions_share_documents_that_did_not_change() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = DocumentStore::load(two_files(&dir))
        .unwrap()
        .into_in_memory()
        .unwrap();
    store.execute_sql_mut("BEGIN").unwrap();
    store.execute_sql_mut(CHANGES[0]).unwrap();

    let committed = store.committed_documents();
    let shared = |i: usize| Arc::ptr_eq(&committed.documents[i], &store.documents()[i]);
    assert!(!shared(0));
    assert!(shared(1));
}

#[test]
fn ranking_follows_the_documents() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = DocumentStore::load(two_files(&dir))
        .unwrap()
        .into_in_memory()
        .unwrap();
    let fresh = dir.path().join("fresh.mq-db");
    let check = |store: &DocumentStore, after: &str| {
        store.save(&fresh).unwrap();
        let fresh = DocumentStore::load(&fresh).unwrap();
        assert_eq!(rows(store, 0, RANKED), rows(&fresh, 0, RANKED), "{after}");
    };
    check(&store, "loading");

    store.add_str("old old old").unwrap();
    check(&store, "adding");

    store.execute_sql_mut(CHANGES[0]).unwrap();
    check(&store, "changing");

    store.execute_sql_mut("BEGIN").unwrap();
    store.execute_sql_mut(CHANGES[1]).unwrap();
    rows(&store, store.write_session, RANKED);
    check(&store, "changing in a transaction");
    store.execute_sql_mut("ROLLBACK").unwrap();
    check(&store, "rolling back");

    assert!(store.remove_document(&dir.path().join("b.md")).unwrap());
    check(&store, "removing");
}

const RANKED: &str = "SELECT content, bm25(content, 'old words') FROM blocks ORDER BY 2 DESC, 1";

#[test]
fn ranking_counts_the_documents_once_per_version() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = DocumentStore::load(two_files(&dir))
        .unwrap()
        .into_in_memory()
        .unwrap();
    rows(&store, 0, RANKED);
    let counted = Arc::clone(store.docs.derived.corpus.get().unwrap());
    rows(&store, 1, RANKED);
    assert!(Arc::ptr_eq(
        &counted,
        store.docs.derived.corpus.get().unwrap()
    ));

    store.execute_sql_mut(CHANGES[0]).unwrap();
    assert!(store.docs.derived.corpus.get().is_none());
}

#[test]
fn ranking_an_empty_store_does_not_fix_its_tokenizer() {
    let mut store = DocumentStore::new();
    rows(&store, 0, RANKED);
    store.set_tokenizer(TokenizerKind::Bigram).unwrap();
    store.add_str("検索の仕組み").unwrap();
    let out = rows(&store, 0, "SELECT bm25(content, '検索') > 0 FROM blocks");
    assert_eq!(out, [["true"]]);
}
