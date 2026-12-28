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
    store.docs.content_hashes.insert(doc_id, hasher.finish());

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
            .any(|b| &*b.content == "A Changed")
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

fn sql(store: &DocumentStore, query: &str) -> Vec<Vec<String>> {
    crate::SqlEngine::new(store)
        .unwrap()
        .execute(query)
        .unwrap()
        .text_rows()
}

fn paths_of(store: &DocumentStore) -> Vec<PathBuf> {
    store
        .documents()
        .iter()
        .filter_map(|d| d.path.clone())
        .collect()
}

#[test]
fn reindex_changed_adds_updates_removes_and_skips() {
    let dir = tempfile::tempdir().unwrap();
    let a = write_md(&dir, "a.md", "# A\n");
    let b = write_md(&dir, "b.md", "# B\n");
    let c = write_md(&dir, "c.md", "# C\n");
    let mut store = DocumentStore::new();
    store
        .reindex_paths(&[a.clone(), b.clone(), c.clone()], false)
        .unwrap();
    let id_b = store
        .documents()
        .iter()
        .find(|d| d.path.as_ref() == Some(&b))
        .unwrap()
        .id;

    std::fs::write(&b, "# B edited\n").unwrap();
    std::fs::remove_file(&c).unwrap();
    let d = write_md(&dir, "d.md", "# D\n");
    let report = store
        .reindex_changed(&[a.clone(), b.clone(), c.clone(), d.clone()])
        .unwrap();

    assert_eq!(report.unchanged, 1);
    assert_eq!(report.updated, vec![b.clone()]);
    assert_eq!(report.removed, vec![c.clone()]);
    assert_eq!(report.added, vec![d.clone()]);
    assert!(report.failed.is_empty());
    assert_eq!(paths_of(&store), vec![a, b.clone(), d]);
    let kept = store
        .documents()
        .iter()
        .find(|d| d.path.as_ref() == Some(&b))
        .unwrap();
    assert_eq!(kept.id, id_b, "an edited document keeps its id");
    let heading = sql(
        &store,
        "SELECT content FROM blocks WHERE block_type = 'heading' AND content LIKE 'B%'",
    );
    assert_eq!(heading, vec![vec!["B edited".to_string()]]);
}

#[test]
fn reindex_changed_ignores_paths_it_never_knew() {
    let dir = tempfile::tempdir().unwrap();
    let a = write_md(&dir, "a.md", "# A\n");
    let mut store = DocumentStore::new();
    store
        .reindex_paths(std::slice::from_ref(&a), false)
        .unwrap();
    let report = store
        .reindex_changed(&[dir.path().join("never-existed.md")])
        .unwrap();
    assert_eq!(report, ReindexReport::default());
    assert_eq!(paths_of(&store), vec![a]);
}

#[test]
fn reindex_changed_does_not_touch_other_documents() {
    let dir = tempfile::tempdir().unwrap();
    let a = write_md(&dir, "a.md", "# A\n");
    let b = write_md(&dir, "b.md", "# B\n");
    let mut store = DocumentStore::new();
    store.reindex_paths(&[a.clone(), b.clone()], false).unwrap();
    // `a` changes on disk, but is not named: it keeps its old content.
    std::fs::write(&a, "# A edited\n").unwrap();
    std::fs::write(&b, "# B edited\n").unwrap();
    let report = store.reindex_changed(std::slice::from_ref(&b)).unwrap();
    assert_eq!(report.updated, vec![b]);
    let rows = sql(
        &store,
        "SELECT count(*) FROM blocks WHERE content = 'A edited'",
    );
    assert_eq!(rows[0][0], "0");
}

#[test]
fn reindex_changed_repeats_and_duplicates_are_harmless() {
    let dir = tempfile::tempdir().unwrap();
    let a = write_md(&dir, "a.md", "# A\n");
    let mut store = DocumentStore::new();
    let first = store.reindex_changed(&[a.clone(), a.clone()]).unwrap();
    assert_eq!(first.added, vec![a.clone()]);
    let again = store.reindex_changed(std::slice::from_ref(&a)).unwrap();
    assert_eq!(
        (again.unchanged, again.added.len(), again.updated.len()),
        (1, 0, 0)
    );
    assert_eq!(store.documents().len(), 1);
}

#[test]
fn reindex_changed_reports_unreadable_paths_and_continues() {
    let dir = tempfile::tempdir().unwrap();
    let a = write_md(&dir, "a.md", "# A\n");
    let sub = dir.path().join("sub");
    std::fs::create_dir(&sub).unwrap(); // exists, but cannot be read as a file
    let mut store = DocumentStore::new();
    let report = store.reindex_changed(&[sub.clone(), a.clone()]).unwrap();
    assert_eq!(report.added, vec![a]);
    assert_eq!(report.failed.len(), 1);
    assert_eq!(report.failed[0].0, sub);
}

#[test]
fn reindex_changed_persists_and_stays_verified_after_reopening() {
    let dir = tempfile::tempdir().unwrap();
    let a = write_md(&dir, "a.md", "# A\n");
    let b = write_md(&dir, "b.md", "# B\n");
    let db = dir.path().join("s.mq-db");
    let mut store = DocumentStore::new();
    store.reindex_paths(&[a.clone(), b.clone()], false).unwrap();
    store.save(&db).unwrap();
    drop(store);

    let mut store = DocumentStore::open(&db).unwrap();
    std::fs::write(&a, "# A edited\n").unwrap();
    std::fs::remove_file(&b).unwrap();
    let c = write_md(&dir, "c.md", "# C\n");
    let report = store
        .reindex_changed(&[a.clone(), b.clone(), c.clone()])
        .unwrap();
    assert_eq!(
        (
            report.updated.len(),
            report.removed.len(),
            report.added.len()
        ),
        (1, 1, 1)
    );
    drop(store);

    let mut reopened = DocumentStore::open(&db).unwrap();
    assert_eq!(paths_of(&reopened), vec![a.clone(), c.clone()]);
    let again = reopened.reindex_changed(&[a, c]).unwrap();
    assert_eq!(again.unchanged, 2, "hashes survived the reload");
}

#[test]
fn a_failed_flush_leaves_the_store_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let a = write_md(&dir, "a.md", "# A\n");
    let b = write_md(&dir, "b.md", "# B\n");
    let db = dir.path().join("s.mq-db");
    let mut store = DocumentStore::new();
    store.reindex_paths(&[a.clone(), b.clone()], false).unwrap();
    store.save(&db).unwrap();
    drop(store);

    let mut store = DocumentStore::open(&db).unwrap();
    store.load_all_blocks().unwrap();
    store.load_all_indexes().unwrap();
    let before: Vec<_> = store.documents().to_vec();
    let hashes_before = store.docs.content_hashes.clone();
    std::fs::write(&a, "# A edited\n").unwrap();
    std::fs::remove_file(&b).unwrap();
    let c = write_md(&dir, "c.md", "# C\n");
    store
        .storage
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .fail_superblock_write_for_test();

    assert!(store.reindex_changed(&[a.clone(), b.clone(), c]).is_err());
    assert_eq!(store.documents(), &before[..]);
    assert_eq!(store.docs.content_hashes, hashes_before);
    // The store refuses further writes until reopened; its memory is unchanged.
}

#[cfg(unix)]
#[test]
fn reindex_changed_keeps_a_document_whose_symlink_target_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let target = write_md(&dir, "target.md", "# T\n");
    let link = dir.path().join("link.md");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let mut store = DocumentStore::new();
    store
        .reindex_paths(std::slice::from_ref(&link), false)
        .unwrap();

    std::fs::remove_file(&target).unwrap();
    let report = store.reindex_changed(std::slice::from_ref(&link)).unwrap();

    assert!(report.removed.is_empty());
    assert_eq!(paths_of(&store), vec![link.clone()]);

    std::fs::remove_file(&link).unwrap();
    let report = store.reindex_changed(std::slice::from_ref(&link)).unwrap();
    assert_eq!(report.removed, vec![link]);
}

#[test]
fn a_document_with_too_many_headings_is_an_error_not_a_panic() {
    let dir = tempfile::tempdir().unwrap();
    let huge = dir.path().join("huge.md");
    let small = dir.path().join("small.md");
    let headings: String = (0..=u16::MAX).map(|i| format!("# h{i}\n\n")).collect();
    std::fs::write(&huge, &headings).unwrap();
    std::fs::write(&small, "# ok\n").unwrap();

    let mut store = crate::DocumentStore::new();
    let report = store.reindex_paths(&[huge.clone(), small], false).unwrap();
    assert_eq!(report.added.len(), 1);
    assert!(report.failed[0].1.contains("at most 65535"), "{report:?}");
    store.save(dir.path().join("a.mq-db")).unwrap();

    // Still queryable in memory, but refused by `save`.
    let mut store = crate::DocumentStore::new();
    store.add_file(&huge).unwrap();
    let error = store
        .save(dir.path().join("b.mq-db"))
        .unwrap_err()
        .to_string();
    assert!(error.contains("huge.md"), "{error}");
}
