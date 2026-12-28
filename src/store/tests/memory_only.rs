use crate::store::*;

fn opened_with_draft(dir: &Path) -> (PathBuf, DocumentStore) {
    let db = dir.join("s.mq-db");
    let mut seed = DocumentStore::new();
    seed.upsert_document(Path::new("a.md"), "# A\n").unwrap();
    seed.save(&db).unwrap();
    let mut store = DocumentStore::open(&db).unwrap();
    store.add_str("# Draft\n").unwrap();
    (db, store)
}

fn saved_headings(db: &Path) -> Vec<String> {
    DocumentStore::verify(db).unwrap();
    DocumentStore::load(db)
        .unwrap()
        .documents()
        .iter()
        .map(|d| d.blocks[0].content.to_string())
        .collect()
}

fn commit_a_registration(store: &mut DocumentStore) {
    store.execute_sql_mut("BEGIN").unwrap();
    store
        .register_table("t", vec!["x".into()], vec![vec!["1".into()]])
        .unwrap();
    store.execute_sql_mut("COMMIT").unwrap();
    assert!(store.committed().tables.contains_key("t"));
}

fn create_a_table(store: &mut DocumentStore) {
    store.execute_sql_mut("CREATE TABLE t (x TEXT)").unwrap();
}

fn append(store: &mut DocumentStore) {
    store.append_str("# B\n").unwrap();
}

fn upsert(store: &mut DocumentStore) {
    store.upsert_document(Path::new("b.md"), "# B\n").unwrap();
}

#[rstest::rstest]
#[case::registration(commit_a_registration, &["A"])]
#[case::create_table(create_a_table, &["A"])]
#[case::append(append, &["A", "B"])]
#[case::upsert(upsert, &["A", "B"])]
fn a_write_leaves_added_documents_in_memory_only(
    #[case] write: fn(&mut DocumentStore),
    #[case] saved: &[&str],
) {
    let dir = tempfile::tempdir().unwrap();
    let (db, mut store) = opened_with_draft(dir.path());

    write(&mut store);
    assert_eq!(&*store.documents()[1].blocks[0].content, "Draft");
    drop(store);

    assert_eq!(saved_headings(&db), saved);
}

#[test]
fn vacuum_saves_added_documents() {
    let dir = tempfile::tempdir().unwrap();
    let (db, mut store) = opened_with_draft(dir.path());

    store.vacuum(&db).unwrap();
    append(&mut store);
    drop(store);

    assert_eq!(saved_headings(&db), ["A", "Draft", "B"]);
}

#[test]
fn a_write_repairs_a_file_listing_a_document_without_blocks() {
    let dir = tempfile::tempdir().unwrap();
    let (db, store) = opened_with_draft(dir.path());
    let entries: Vec<_> = store
        .docs
        .documents
        .iter()
        .map(|d| CatalogEntry {
            document_id: d.id,
            path: None,
            blocks_at: d.blocks_at,
            num_blocks: d.block_count,
            zone_map_bytes: encode_zone_map(&d.zone_maps),
            index_at: d.index_at,
        })
        .collect();
    store
        .storage
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .flush_catalog(&CatalogRef {
            entries: &entries,
            custom_tables: &[],
            content_hashes: &[],
            views: &[],
            tokenizer: store.tokenizer,
            vector_indexes: &[],
            ..Default::default()
        })
        .unwrap();
    drop(store);
    assert!(DocumentStore::load(&db).is_err());

    append(&mut DocumentStore::open(&db).unwrap());

    assert_eq!(saved_headings(&db), ["A", "B"]);
}
