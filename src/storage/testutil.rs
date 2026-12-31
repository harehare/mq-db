//! Helpers shared by the storage tests: scratch file paths and `proptest`
//! strategies for the persisted types.

use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use proptest::prelude::*;

use crate::storage::record::BlobRef;
use crate::{
    block::DocumentId,
    indexes::TokenizerKind,
    storage::{
        Superblock,
        catalog::{
            CatalogData, CatalogEntry, ColumnType, CustomTableEntry, VectorIndexEntry, ViewEntry,
        },
        page::{Generation, PageId},
    },
};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A fresh path under `target/mq-db-storage-tests`; nothing exists there yet.
pub(crate) fn test_file_path(name: &str) -> PathBuf {
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time before UNIX_EPOCH")
        .as_nanos();
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("mq-db-storage-tests");
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(format!("{name}-{timestamp}-{unique}.mq-db"))
}

/// Removes a test store and its `.tmp` sibling.
pub(crate) fn cleanup(path: &Path) {
    let _ = std::fs::remove_file(path);
    let tmp_path = PathBuf::from(format!("{}.tmp", path.to_string_lossy()));
    let _ = std::fs::remove_file(tmp_path);
}

/// A page id a store could plausibly hold; never page 0, the file header.
pub(crate) fn arb_page_id() -> impl Strategy<Value = PageId> {
    (1u32..1_000_000).prop_map(PageId::new)
}

pub(crate) fn arb_page_link() -> impl Strategy<Value = Option<PageId>> {
    prop::option::of(arb_page_id())
}

/// Short printable text, as names, paths and SQL appear in a catalog.
pub(crate) fn arb_text() -> impl Strategy<Value = String> {
    "\\PC{0,16}"
}

pub(crate) fn arb_tokenizer() -> impl Strategy<Value = TokenizerKind> {
    prop::sample::select(vec![
        TokenizerKind::Word,
        TokenizerKind::Bigram,
        TokenizerKind::Trigram,
    ])
}

pub(crate) fn arb_superblock() -> impl Strategy<Value = Superblock> {
    // `catalog_root` must lie inside the committed pages and past the header and
    // superblocks, or the superblock is invalid by definition.
    (1u64..u64::MAX, 4u32..1_000_000).prop_flat_map(|(generation, committed_pages)| {
        (3u32..committed_pages).prop_map(move |root| Superblock {
            generation: Generation::new(generation),
            catalog_root: PageId::new(root),
            committed_pages,
        })
    })
}

fn arb_record() -> impl Strategy<Value = Option<BlobRef>> {
    (arb_page_link(), any::<u16>(), any::<u32>())
        .prop_map(|(page, offset, len)| page.map(|page| BlobRef::Packed { page, offset, len }))
}

fn arb_entry(document_id: DocumentId) -> impl Strategy<Value = CatalogEntry> {
    (
        prop::option::of(arb_text()),
        arb_record(),
        any::<u32>(),
        prop::collection::vec(any::<u8>(), 0..40),
        arb_record(),
    )
        .prop_map(
            move |(path, blocks_at, num_blocks, zone_map_bytes, index_at)| CatalogEntry {
                document_id,
                path,
                blocks_at,
                num_blocks,
                zone_map_bytes,
                index_at,
            },
        )
}

fn arb_custom_table(name: String) -> impl Strategy<Value = CustomTableEntry> {
    (
        prop::collection::vec(arb_text(), 1..5),
        arb_page_link(),
        arb_page_link(),
        any::<u32>(),
    )
        .prop_flat_map(move |(columns, first_row_page, last_row_page, num_rows)| {
            let width = columns.len();
            let name = name.clone();
            (
                prop::collection::vec(0..width, 0..=width),
                prop::collection::vec(prop::collection::vec(0..width, 1..=width), 0..3),
                prop_oneof![
                    Just(vec![]),
                    prop::collection::vec(
                        prop_oneof![
                            Just(ColumnType::Text),
                            Just(ColumnType::Integer),
                            Just(ColumnType::Real),
                            Just(ColumnType::InferredInteger),
                            Just(ColumnType::InferredReal)
                        ],
                        width
                    ),
                ],
                prop::collection::vec((0..width, arb_text()), 0..=width),
                prop::collection::vec(
                    (arb_text(), prop::collection::vec(0..width, 1..=width)),
                    0..3,
                ),
            )
                .prop_map(move |(not_null, unique, types, defaults, indexes)| {
                    CustomTableEntry {
                        name: name.clone(),
                        columns: columns.clone(),
                        first_row_page,
                        last_row_page,
                        num_rows,
                        not_null,
                        unique,
                        types,
                        defaults,
                        indexes: indexes
                            .into_iter()
                            .map(|(name, columns)| crate::storage::catalog::TableIndex {
                                name,
                                columns,
                                unique: false,
                            })
                            .collect(),
                    }
                })
        })
}

fn arb_vector_index(name: String) -> impl Strategy<Value = VectorIndexEntry> {
    (arb_text(), arb_text(), arb_page_id(), any::<u32>()).prop_map(
        move |(table, column, first_page, table_rows)| VectorIndexEntry {
            name: name.clone(),
            table,
            column,
            first_page,
            table_rows,
        },
    )
}

/// How many documents a catalog has: usually few, sometimes enough (over 64) to
/// take the segmented layout.
fn arb_entry_count() -> impl Strategy<Value = usize> {
    prop_oneof![3 => 0usize..6, 1 => 65usize..140]
}

/// A catalog with unique ids and names, as a store always holds.
pub(crate) fn arb_catalog() -> impl Strategy<Value = CatalogData> {
    let entries = arb_entry_count().prop_flat_map(|n| {
        (0..n)
            .map(|i| arb_entry(DocumentId::new(i as u32 * 7 + 1)))
            .collect::<Vec<_>>()
    });
    let custom_tables = (0usize..4).prop_flat_map(|n| {
        (0..n)
            .map(|i| arb_custom_table(format!("table{i}")))
            .collect::<Vec<_>>()
    });
    let views = (0usize..3).prop_flat_map(|n| {
        (0..n)
            .map(|i| {
                arb_text().prop_map(move |sql| ViewEntry {
                    name: format!("view{i}"),
                    sql,
                })
            })
            .collect::<Vec<_>>()
    });
    let vector_indexes = (0usize..3).prop_flat_map(|n| {
        (0..n)
            .map(|i| arb_vector_index(format!("index{i}")))
            .collect::<Vec<_>>()
    });
    // Keyed by document id, as the store keeps them. Many keys name a real document,
    // so the segmented layout files them with it; the rest are orphans.
    let entries_and_hashes = entries.prop_flat_map(|entries| {
        let ids: Vec<DocumentId> = entries.iter().map(|e| e.document_id).collect();
        let key = if ids.is_empty() {
            any::<u32>().prop_map(DocumentId::new).boxed()
        } else {
            prop_oneof![3 => prop::sample::select(ids), 1 => any::<u32>().prop_map(DocumentId::new)]
                .boxed()
        };
        let max = entries.len().min(80) + 4;
        let hashes = prop::collection::btree_map(key, any::<u64>(), 0..max)
            .prop_map(|m| m.into_iter().collect::<Vec<_>>());
        (Just(entries), hashes)
    });

    (
        entries_and_hashes,
        custom_tables,
        views,
        arb_tokenizer(),
        vector_indexes,
    )
        .prop_map(
            |((entries, content_hashes), custom_tables, views, tokenizer, vector_indexes)| {
                CatalogData {
                    entries,
                    custom_tables,
                    content_hashes,
                    views,
                    tokenizer,
                    vector_indexes,
                    next_document_id: DocumentId::new(0),
                }
            },
        )
}
