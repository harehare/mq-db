use super::*;

#[test]
fn storage_round_trip_multi_page_document() {
    let path = test_file_path("multi-page");
    cleanup(&path);

    let blocks: Vec<Block> = (0..32)
        .map(|id| {
            let mut block = sample_block(BlockType::Paragraph, id + 1);
            block.content = "x".repeat(PAGE_BODY_SIZE / 2).into();
            block.pre = id * 2;
            block.post = id * 2 + 1;
            block
        })
        .collect();
    let document = Document::new(crate::block::DocumentId::new(1), None, blocks.clone());

    let mut storage = Storage::create(&path).unwrap();
    let first_page = storage.write_document(&document).unwrap();
    let catalog_entry = CatalogEntry {
        document_id: document.id,
        path: None,
        blocks_at: Some(first_page),
        num_blocks: document.blocks.len() as u32,
        zone_map_bytes: encode_zone_map(&document.zone_maps),
        index_at: None,
    };
    storage
        .flush_catalog(&CatalogRef {
            entries: &[catalog_entry],
            ..Default::default()
        })
        .unwrap();
    drop(storage);

    let mut reopened = Storage::open(&path).unwrap();
    let CatalogData {
        entries: catalog, ..
    } = reopened.load_catalog().unwrap();
    assert_eq!(catalog.len(), 1);
    assert_eq!(
        decode_zone_map(&catalog[0].zone_map_bytes).unwrap(),
        document.zone_maps
    );
    let decoded_blocks = reopened
        .read_blocks(Some(first_page), document.blocks.len() as u32)
        .unwrap();
    assert_eq!(decoded_blocks, blocks);

    cleanup(&path);
}

#[test]
fn document_store_save_load_round_trip() {
    let path = test_file_path("store-save-load");
    cleanup(&path);

    let mut store = DocumentStore::new();
    store
        .add_str(
            "---\ntitle: Demo\ntags: [db, rust]\n---\n# Intro\n\nParagraph\n\n```rust\nfn main() {}\n```\n",
        )
        .unwrap();
    store
        .add_str("## Usage\n\n- item one\n- item two\n")
        .unwrap();

    store.save(&path).unwrap();
    let loaded = DocumentStore::load(&path).unwrap();

    assert_eq!(loaded.len(), store.len());
    // Compare blocks and zone_maps only; blocks_at / index_at
    // are storage-layer fields set after writing to disk.
    for (l, s) in loaded.documents().iter().zip(store.documents().iter()) {
        assert_eq!(l.id, s.id);
        assert_eq!(l.blocks, s.blocks);
        assert_eq!(l.zone_maps, s.zone_maps);
    }

    cleanup(&path);
}

#[test]
fn persisted_index_round_trip() {
    use crate::{SqlEngine, indexes::DocumentIndex};

    let path = test_file_path("index-round-trip");
    cleanup(&path);

    let mut store = DocumentStore::new();
    store
        .add_str("# Hello\n\n## Arch\n\nDetails\n\n```rust\ncode\n```\n")
        .unwrap();
    store.add_str("## Usage\n\n- item\n").unwrap();
    store.save(&path).unwrap();

    // Open lazily: catalog + indexes only
    let mut opened = DocumentStore::open_without_blocks(&path).unwrap();
    assert!(
        opened.documents()[0].blocks.is_empty(),
        "blocks not loaded yet"
    );

    // Load blocks and indexes from file
    opened.load_all_blocks().unwrap();
    opened.load_all_indexes().unwrap();

    assert!(!opened.documents()[0].blocks.is_empty(), "blocks loaded");
    assert!(opened.docs.indexes[0].is_some(), "index cached");

    // Index round-trip: verify the loaded index matches a freshly built one
    for (i, doc) in opened.documents().iter().enumerate() {
        let from_file = opened.docs.indexes[i].as_deref().unwrap().clone();
        let from_blocks = DocumentIndex::build(&doc.blocks, crate::indexes::TokenizerKind::Word);
        assert_eq!(
            from_file.to_bytes(),
            from_blocks.to_bytes(),
            "index mismatch for doc {i}"
        );
    }

    // SqlEngine should use cached indexes (no rebuild cost)
    let engine = SqlEngine::new(&opened).unwrap();
    let out = engine.execute("SELECT count(*) FROM blocks").unwrap();
    assert!(!out.text_rows().is_empty());

    cleanup(&path);
}

#[test]
fn save_then_open_round_trips_term_index_for_match_and_score() {
    use crate::SqlEngine;

    let path = test_file_path("term-index-round-trip");
    cleanup(&path);

    let mut store = DocumentStore::new();
    store
        .add_str("# Doc\n\nThe quick brown fox jumps over the lazy dog\n")
        .unwrap();
    store.save(&path).unwrap();

    let mut opened = DocumentStore::open(&path).unwrap();
    opened.load_all_blocks().unwrap();
    opened.load_all_indexes().unwrap();

    let engine = SqlEngine::new(&opened).unwrap();
    let out = engine
        .execute("SELECT content FROM blocks WHERE match(content, 'fox dog')")
        .unwrap();
    assert_eq!(out.text_rows().len(), 1);

    cleanup(&path);
}

#[test]
fn persisted_index_round_trip_large_block_content() {
    use crate::indexes::DocumentIndex;

    // A single block whose content exceeds 64KB must not desync the
    // index's by_content length prefix (was u16, truncating/wrapping).
    let path = test_file_path("index-round-trip-large-block");
    cleanup(&path);

    let big_code = "x".repeat(70_000);
    let content = format!("# Title\n\n```text\n{big_code}\n```\n");

    let mut store = DocumentStore::new();
    store.add_str(&content).unwrap();
    store.save(&path).unwrap();

    let mut opened = DocumentStore::open(&path).unwrap();
    opened.load_all_blocks().unwrap();
    opened.load_all_indexes().unwrap();

    let doc = &opened.documents()[0];
    let from_file = opened.docs.indexes[0].as_deref().unwrap().clone();
    let from_blocks = DocumentIndex::build(&doc.blocks, crate::indexes::TokenizerKind::Word);
    assert_eq!(from_file.to_bytes(), from_blocks.to_bytes());

    cleanup(&path);
}
