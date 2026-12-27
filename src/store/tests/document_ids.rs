use crate::store::*;

#[rstest::rstest]
fn the_id_of_a_removed_document_is_not_used_again(
    #[values(1, 70)] documents: usize,
    #[values(false, true)] vacuum: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("s.mq-db");
    let last = Path::new("last.md");
    let mut store = DocumentStore::new();

    // More than 64 use the segmented catalog.
    for i in 1..documents {
        store
            .upsert_document(Path::new(&format!("{i}.md")), "# x\n")
            .unwrap();
    }

    let (first, _) = store.upsert_document(last, "# x\n").unwrap();
    store.save(&db).unwrap();

    let mut store = DocumentStore::open(&db).unwrap();
    store.load_all_blocks().unwrap();
    assert!(store.remove_document(last).unwrap());

    if vacuum {
        store.vacuum(&db).unwrap();
    }

    drop(store);

    // Another commit in between keeps it.
    let store = DocumentStore::open(&db).unwrap();
    crate::SqlEngine::new(&store)
        .unwrap()
        .execute("CREATE TABLE t (a INT)")
        .unwrap();
    drop(store);

    assert!(DocumentStore::load(&db).unwrap().next_doc_id > first);
    let mut store = DocumentStore::open(&db).unwrap();
    store.load_all_blocks().unwrap();
    let (second, created) = store.upsert_document(last, "# x\n").unwrap();
    assert!(created);
    assert!(second > first);
}
