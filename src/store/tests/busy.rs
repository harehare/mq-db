use crate::store::*;
use crate::{MqdbError, SqlEngine};

fn pages(store: &DocumentStore) -> Option<u32> {
    store
        .storage
        .lock()
        .unwrap()
        .as_ref()
        .map(Storage::num_pages)
}

#[rstest::rstest]
fn document_changes_are_refused_during_another_sessions_transaction(
    #[values(false, true)] on_disk: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("new.md");
    // Spans several pages.
    let text = "# New\n\nsome text here\n\n".repeat(5_000);
    std::fs::write(&source, &text).unwrap();
    let old = Path::new("old.md");
    let mut store = DocumentStore::new();
    let (id, _) = store.upsert_document(old, "# Old\n").unwrap();

    if on_disk {
        let db = dir.path().join("s.mq-db");
        store.save(&db).unwrap();
        store = DocumentStore::open(&db).unwrap();
        store.load_all_blocks().unwrap();
    }

    let session = DocumentStore::new_session_id();
    let run = |store: &DocumentStore, sql: &str| {
        SqlEngine::with_session(store, session)
            .unwrap()
            .execute(sql)
            .unwrap();
    };
    run(&store, "BEGIN");
    let before = (
        store.docs.documents.clone(),
        store.docs.content_hashes.clone(),
        store.next_doc_id,
        pages(&store),
    );
    type Change<'a> = Box<dyn Fn(&mut DocumentStore) -> Result<(), MqdbError> + 'a>;
    let files = [source.clone()];
    let changes: Vec<(&str, Change)> = vec![
        ("add_str", Box::new(|s| s.add_str(&text).map(drop))),
        ("add_file", Box::new(|s| s.add_file(&source).map(drop))),
        ("append_str", Box::new(|s| s.append_str(&text).map(drop))),
        (
            "append_file",
            Box::new(|s| s.append_file(&source).map(drop)),
        ),
        (
            "replace_document",
            Box::new(|s| s.replace_document(id, &text, None)),
        ),
        (
            "replace_documents",
            Box::new(|s| s.replace_documents(&[(id, text.clone(), None)])),
        ),
        (
            "upsert_document, new",
            Box::new(|s| s.upsert_document(&source, &text).map(drop)),
        ),
        (
            "upsert_document, existing",
            Box::new(|s| s.upsert_document(old, &text).map(drop)),
        ),
        (
            "remove_document",
            Box::new(|s| s.remove_document(old).map(drop)),
        ),
        (
            "apply_changes",
            Box::new(|s| s.apply_changes(vec![DocumentChange::Remove { path: old.into() }])),
        ),
        (
            "reindex_changed",
            Box::new(|s| s.reindex_changed(&files).map(drop)),
        ),
        (
            "reindex_paths",
            Box::new(|s| s.reindex_paths(&files, true).map(drop)),
        ),
    ];

    for (name, change) in &changes {
        let result = change(&mut store);
        assert!(matches!(result, Err(MqdbError::Busy)), "{name}: {result:?}");
        let now = (
            store.docs.documents.clone(),
            store.docs.content_hashes.clone(),
            store.next_doc_id,
            pages(&store),
        );
        assert!(now == before, "{name} left something behind");
    }

    run(&store, "ROLLBACK");
    store.upsert_document(&source, &text).unwrap();
}
