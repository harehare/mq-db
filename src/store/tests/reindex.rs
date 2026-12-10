use crate::store::*;

fn write_md(dir: &tempfile::TempDir, name: &str, content: &str) -> PathBuf {
    let path = dir.path().join(name);
    std::fs::write(&path, content).unwrap();
    path
}

#[test]
fn reindex_in_memory_store_adds_new_files() {
    let dir = tempfile::tempdir().unwrap();
    let a = write_md(&dir, "a.md", "# A\n\nHello\n");
    let b = write_md(&dir, "b.md", "# B\n\nWorld\n");

    let mut store = DocumentStore::new();
    let report = store.reindex_paths(&[a.clone(), b.clone()], false).unwrap();

    assert_eq!(report.added, vec![a, b]);
    assert!(report.updated.is_empty());
    assert_eq!(report.unchanged, 0);
    assert!(report.removed.is_empty());
    assert!(report.failed.is_empty());
    assert_eq!(store.documents().len(), 2);
}

#[test]
fn reindex_skips_unchanged_file_on_second_run() {
    let dir = tempfile::tempdir().unwrap();
    let a = write_md(&dir, "a.md", "# A\n\nHello\n");

    let mut store = DocumentStore::new();
    store
        .reindex_paths(std::slice::from_ref(&a), false)
        .unwrap();
    let doc_id_before = store.documents()[0].id;

    let report = store
        .reindex_paths(std::slice::from_ref(&a), false)
        .unwrap();

    assert!(report.added.is_empty());
    assert!(report.updated.is_empty());
    assert_eq!(report.unchanged, 1);
    assert_eq!(store.documents()[0].id, doc_id_before);
}

#[test]
fn reindex_reparses_documents_hashed_by_an_older_block_model() {
    let dir = tempfile::tempdir().unwrap();
    let a = write_md(&dir, "a.md", "# A\n\nSee [docs](d.md) now.\n");
    let mut store = DocumentStore::new();
    store
        .reindex_paths(std::slice::from_ref(&a), false)
        .unwrap();
    let doc_id = store.documents()[0].id;
    // What a store written before BLOCK_MODEL_VERSION existed holds.
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    std::fs::read_to_string(&a)
        .unwrap()
        .as_bytes()
        .hash(&mut hasher);
    store.content_hashes.insert(doc_id, hasher.finish());

    let report = store
        .reindex_paths(std::slice::from_ref(&a), false)
        .unwrap();

    assert_eq!(report.updated, vec![a]);
    assert_eq!(report.unchanged, 0);
    assert_eq!(store.documents()[0].id, doc_id);
}

#[test]
fn reindex_replaces_changed_file_keeping_document_id() {
    let dir = tempfile::tempdir().unwrap();
    let a = write_md(&dir, "a.md", "# A\n\nHello\n");

    let mut store = DocumentStore::new();
    store
        .reindex_paths(std::slice::from_ref(&a), false)
        .unwrap();
    let doc_id_before = store.documents()[0].id;

    std::fs::write(&a, "# A Changed\n\nNew body\n").unwrap();
    let report = store
        .reindex_paths(std::slice::from_ref(&a), false)
        .unwrap();

    assert!(report.added.is_empty());
    assert_eq!(report.updated, vec![a]);
    assert_eq!(report.unchanged, 0);
    assert_eq!(store.documents()[0].id, doc_id_before);
    assert!(
        store.documents()[0]
            .blocks
            .iter()
            .any(|b| b.content == "A Changed")
    );
}

#[test]
fn reindex_prune_removes_missing_paths() {
    let dir = tempfile::tempdir().unwrap();
    let a = write_md(&dir, "a.md", "# A\n");
    let b = write_md(&dir, "b.md", "# B\n");

    let mut store = DocumentStore::new();
    store.reindex_paths(&[a.clone(), b.clone()], false).unwrap();
    assert_eq!(store.documents().len(), 2);

    let report = store.reindex_paths(std::slice::from_ref(&a), true).unwrap();

    assert_eq!(report.removed, vec![b]);
    assert_eq!(report.unchanged, 1);
    assert_eq!(store.documents().len(), 1);
    assert_eq!(store.documents()[0].path.as_deref(), Some(a.as_path()));
}

#[test]
fn reindex_on_backing_store_persists_hash_across_reload() {
    let dir = tempfile::tempdir().unwrap();
    let a = write_md(&dir, "a.md", "# A\n\nHello\n");
    let db_path = dir.path().join("store.mq-db");

    let mut store = DocumentStore::new();
    store
        .reindex_paths(std::slice::from_ref(&a), false)
        .unwrap();
    store.save(&db_path).unwrap();

    let mut reopened = DocumentStore::open(&db_path).unwrap();
    let report = reopened
        .reindex_paths(std::slice::from_ref(&a), false)
        .unwrap();

    assert_eq!(report.unchanged, 1);
    assert!(report.added.is_empty());
    assert!(report.updated.is_empty());
}

#[test]
fn reindex_reports_failure_for_unreadable_path_without_aborting_others() {
    let dir = tempfile::tempdir().unwrap();
    let a = write_md(&dir, "a.md", "# A\n");
    let missing = dir.path().join("does-not-exist.md");

    let mut store = DocumentStore::new();
    let report = store
        .reindex_paths(&[a.clone(), missing.clone()], false)
        .unwrap();

    assert_eq!(report.added, vec![a]);
    assert_eq!(report.failed.len(), 1);
    assert_eq!(report.failed[0].0, missing);
}

#[test]
fn replaced_documents_stay_verified_files_after_reopening() {
    let dir = tempfile::tempdir().unwrap();
    let a = write_md(&dir, "a.md", "# A\n");
    let db = dir.path().join("s.mq-db");
    let mut store = DocumentStore::new();
    store
        .reindex_paths(std::slice::from_ref(&a), false)
        .unwrap();
    store.save(&db).unwrap();
    drop(store);

    let mut store = DocumentStore::open(&db).unwrap();
    store.load_all_blocks().unwrap();
    store.load_all_indexes().unwrap();
    let id = store.documents()[0].id;
    let edited = "# Edited\n".to_string();
    std::fs::write(&a, &edited).unwrap();
    store
        .replace_documents(&[(id, edited.clone(), Some(a.clone()))])
        .unwrap();
    assert_eq!(store.verified_file_contents().len(), 1);
    drop(store);

    let reopened = DocumentStore::load(&db).unwrap();
    assert_eq!(
        reopened.verified_file_contents(),
        vec![(a, edited)],
        "the edited file is still eligible for MQ queries"
    );
}
