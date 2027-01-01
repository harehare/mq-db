//! The catalog: which documents, tables, views and indexes a store holds, and
//! where their pages are.
//!
//! A catalog is a byte string stored as a chain of `CATALOG` pages (see
//! `storage::page` for the page layout); the chain's first page is the catalog
//! root. All integers are little-endian (see `storage::wire`).
//!
//! ## Inline layout (up to [`SEGMENT_ENTRIES`] documents)
//!
//! ```text
//! entry_count u32 | entry_count x entry | tail
//! ```
//!
//! ## Segmented layout (more documents)
//!
//! The root holds only pointers, so a commit rewrites the segments that changed.
//!
//! ```text
//! root:    SEGMENTED_MARKER u32 (0xFFFF_FFFF) | segment_count u32
//!          | segment_count x first_page u32 | tail
//! segment: entry_count u32 | entry_count x entry
//!          | hash_count u32 | hash_count x (document_id u32, content_hash u64)
//! ```
//!
//! ## entry
//!
//! ```text
//! document_id u32
//! path:           0 | 1 len u16 | utf-8
//! blocks_at       ref
//! num_blocks u32
//! zone_map:       len u32 | bytes        (see `codec::encode_zone_map`)
//! index_at        ref
//!
//! ref: page u32 (0 = none) | from v10, unless none: offset u16 | len u32
//! ```
//!
//! ## tail
//!
//! Sections follow in this order. A reader treats a section whose bytes are
//! missing as empty, so a file written before a section existed still opens;
//! that is why new sections may only be appended. The last eight are written
//! only when they have content, so other stores stay byte-identical.
//!
//! ```text
//! custom tables:  count u32 | count x (name: len u16 | utf-8,
//!                     columns: count u16 | count x (len u16 | utf-8),
//!                     first_row_page u32, last_row_page u32, num_rows u32)
//! content hashes: count u32 | count x (document_id u32, content_hash u64)
//! views:          count u32 | count x (name: len u16 | utf-8, sql: len u16 | utf-8)
//! tokenizer:      u8                      (absent = Word)
//! vector indexes: count u32 | count x (name, table, column: len u16 | utf-8 each,
//!                     first_page u32, table_rows u32)
//! constraints:    count u32 | count x (table name: len u16 | utf-8,
//!                     not_null: columns, unique: group_count u16 | group_count x columns)
//!     columns = count u16 | count x column u16
//! column types:   count u32 | count x (table name: len u16 | utf-8,
//!                     count u16 | count x u8: 0 text, 1 integer, 2 real)
//! defaults:       count u32 | count x (table name: len u16 | utf-8,
//!                     count u16 | count x (column u16, sql: len u16 | utf-8))
//! table indexes:  count u32 | count x (table name: len u16 | utf-8,
//!                     count u16 | count x (name: len u16 | utf-8, columns))
//! next document:  id u32                  (absent = one after the largest id)
//! unique indexes: count u32 | count x (table name: len u16 | utf-8,
//!                     count u16 | count x index name: len u16 | utf-8)
//! inferred types: count u32 | count x (table name: len u16 | utf-8, columns)
//! ```
//!
//! Inferred types mark numeric columns of the column types section. They are kept
//! apart so that a reader without them still opens the file, taking those columns
//! as declared.
//!
//! A page link of 0 means "none": page 0 is the file header, so no chain starts there.

use std::collections::HashSet;

use crate::{
    block::DocumentId,
    error::MqdbError,
    indexes::TokenizerKind,
    storage::page::{
        CatalogDigest, PAGE_BODY_SIZE, PAGE_HEADER_SIZE, PageFile, PageHeader, PageId, PageType,
        make_page, parse_page_header,
    },
    storage::record::BlobRef,
    storage::wire::{Decoder, PutBytes, leading_u64},
};

#[derive(Debug, Clone, PartialEq)]
pub struct CatalogEntry {
    pub document_id: DocumentId,
    pub path: Option<String>,
    pub blocks_at: Option<BlobRef>,
    pub num_blocks: u32,
    pub zone_map_bytes: Vec<u8>,
    /// The persisted secondary index, if stored.
    pub index_at: Option<BlobRef>,
}

/// A custom table's catalog entry. Rows live in their own page chain, so
/// appending doesn't rewrite them.
#[derive(Debug, Clone, PartialEq)]
pub struct CustomTableEntry {
    pub name: String,
    pub columns: Vec<String>,
    /// First page of the row chain; `None` until rows are persisted.
    pub first_row_page: Option<PageId>,
    /// Last page of the row chain; new rows are appended after this page.
    pub last_row_page: Option<PageId>,
    pub num_rows: u32,
    /// Columns declared `NOT NULL`, by position.
    pub not_null: Vec<usize>,
    /// `UNIQUE` column groups, by position.
    pub unique: Vec<Vec<usize>>,
    /// Declared types by position; empty when every column is text.
    pub types: Vec<ColumnType>,
    /// `DEFAULT` expressions as SQL text, with the position of their column.
    pub defaults: Vec<(usize, String)>,
    pub indexes: Vec<TableIndex>,
}

/// An index on columns of a custom table. Only its definition is stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableIndex {
    pub name: String,
    /// By position, at least one.
    pub columns: Vec<usize>,
    /// Whether it added one of the table's [`CustomTableEntry::unique`] groups.
    pub unique: bool,
}

/// How the cells of a custom table column are read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ColumnType {
    #[default]
    Text,
    Integer,
    Real,
    /// `Integer` inferred from values by `CREATE TABLE AS`; text is stored as written.
    InferredInteger,
    /// `Real`, inferred likewise; an integer that a float would round stays one.
    InferredReal,
}

impl ColumnType {
    fn is_inferred(self) -> bool {
        matches!(self, Self::InferredInteger | Self::InferredReal)
    }

    /// The inferred form of a declared numeric type.
    fn inferred(self) -> Option<Self> {
        match self {
            Self::Integer => Some(Self::InferredInteger),
            Self::Real => Some(Self::InferredReal),
            Self::Text | Self::InferredInteger | Self::InferredReal => None,
        }
    }
}

/// A persisted `CREATE VIEW`.
#[derive(Debug, Clone, PartialEq)]
pub struct ViewEntry {
    pub name: String,
    pub sql: String,
}

/// A persisted vector index over a custom table column, stored as a blob in a
/// trailing catalog section that older readers ignore.
#[derive(Debug, Clone, PartialEq)]
pub struct VectorIndexEntry {
    pub name: String,
    pub table: String,
    pub column: String,
    /// First page of the index blob.
    pub first_page: PageId,
    /// How many rows the index covers. The table may have more, appended later; before
    /// format 10 any other count meant a stale index.
    pub table_rows: u32,
}

/// Everything a catalog commit holds, borrowed from the caller for writing.
#[derive(Debug, Clone, Copy, Default)]
pub struct CatalogRef<'a> {
    pub entries: &'a [CatalogEntry],
    pub custom_tables: &'a [CustomTableEntry],
    /// `(document id, content hash)` pairs used to skip unchanged documents.
    pub content_hashes: &'a [(DocumentId, u64)],
    pub views: &'a [ViewEntry],
    pub tokenizer: TokenizerKind,
    pub vector_indexes: &'a [VectorIndexEntry],
    /// The id for the next new document. Stored only if larger than the entries tell.
    pub next_document_id: DocumentId,
}

/// A catalog read from a page file; see [`CatalogRef`] for the fields.
#[derive(Debug, Clone, PartialEq)]
pub struct CatalogData {
    pub entries: Vec<CatalogEntry>,
    pub custom_tables: Vec<CustomTableEntry>,
    pub content_hashes: Vec<(DocumentId, u64)>,
    pub views: Vec<ViewEntry>,
    pub tokenizer: TokenizerKind,
    pub vector_indexes: Vec<VectorIndexEntry>,
    /// 0 if not stored.
    pub next_document_id: DocumentId,
}

fn invalid_data(message: impl Into<String>) -> MqdbError {
    MqdbError::Storage(message.into())
}

/// Rejects a catalog the encoder cannot represent, so callers get an error
/// instead of the encoder's panic.
fn check_catalog_encodable(catalog: &CatalogRef) -> Result<(), MqdbError> {
    const MAX: usize = u16::MAX as usize;
    let text = |what: &str, s: &str| {
        if s.len() > MAX {
            return Err(invalid_data(format!("a {what} is longer than {MAX} bytes")));
        }

        Ok(())
    };
    let count = |what: &str, n: usize| {
        if n > MAX {
            return Err(invalid_data(format!(
                "a table has {n} {what}, more than {MAX}"
            )));
        }

        Ok(())
    };

    for entry in catalog.entries {
        text("document path", entry.path.as_deref().unwrap_or_default())?;
    }

    for table in catalog.custom_tables {
        text("table name", &table.name)?;
        count("columns", table.columns.len())?;
        count("unique constraints", table.unique.len())?;

        for group in &table.unique {
            count("columns in a unique constraint", group.len())?;
        }

        count("column defaults", table.defaults.len())?;

        for column in &table.columns {
            text("column name", column)?;
        }

        for (_, sql) in &table.defaults {
            text("column default", sql)?;
        }

        count("indexes", table.indexes.len())?;

        for index in &table.indexes {
            text("index name", &index.name)?;
            count("columns in an index", index.columns.len())?;
        }
    }

    for view in catalog.views {
        text("view name", &view.name)?;
        text("view query", &view.sql)?;
    }

    for index in catalog.vector_indexes {
        text("vector index name", &index.name)?;
        text("table name", &index.table)?;
        text("column name", &index.column)?;
    }

    Ok(())
}

fn encode_ref(out: &mut Vec<u8>, at: Option<BlobRef>) {
    out.put_page_link(at.map(BlobRef::first_page));

    if let Some(BlobRef::Packed { offset, len, .. }) = at {
        out.put_u16(offset);
        out.put_u32(len);
    }
}

fn decode_ref(decoder: &mut Decoder<'_>, packed: bool) -> Result<Option<BlobRef>, MqdbError> {
    let Some(page) = decoder.read_page_link()? else {
        return Ok(None);
    };

    Ok(Some(if packed {
        BlobRef::Packed {
            page,
            offset: decoder.read_u16()?,
            len: decoder.read_u32()?,
        }
    } else {
        BlobRef::Chain(page)
    }))
}

fn encode_entry(out: &mut Vec<u8>, entry: &CatalogEntry) {
    out.put_u32(entry.document_id.get());

    match &entry.path {
        Some(path) => {
            out.put_bool(true);
            out.put_str_u16(path, "catalog path length");
        }
        None => out.put_bool(false),
    }

    encode_ref(out, entry.blocks_at);
    out.put_u32(entry.num_blocks);
    out.put_len_u32(entry.zone_map_bytes.len(), "zone map length");
    out.extend_from_slice(&entry.zone_map_bytes);
    encode_ref(out, entry.index_at);
}

fn decode_entry(decoder: &mut Decoder<'_>, packed: bool) -> Result<CatalogEntry, MqdbError> {
    let document_id = DocumentId::new(decoder.read_u32()?);
    let path = match decoder.read_u8()? {
        0 => None,
        1 => Some(decoder.read_str_u16()?),
        value => return Err(invalid_data(format!("invalid path presence tag: {value}"))),
    };
    let blocks_at = decode_ref(decoder, packed)?;
    let num_blocks = decoder.read_u32()?;
    let zone_map_len = decoder.read_count_u32("zone map length")?;
    let zone_map_bytes = decoder.read_bytes(zone_map_len)?.to_vec();
    let index_at = decode_ref(decoder, packed)?;
    Ok(CatalogEntry {
        document_id,
        path,
        blocks_at,
        num_blocks,
        zone_map_bytes,
        index_at,
    })
}

fn serialize_catalog(catalog: &CatalogRef) -> Vec<u8> {
    let mut out = Vec::new();
    out.put_len_u32(catalog.entries.len(), "catalog entry count");

    for entry in catalog.entries {
        encode_entry(&mut out, entry);
    }

    serialize_tail(&mut out, catalog);
    out
}

/// Everything after the document entries.
fn serialize_tail(out: &mut Vec<u8>, catalog: &CatalogRef) {
    let CatalogRef {
        custom_tables,
        content_hashes,
        views,
        tokenizer,
        vector_indexes,
        next_document_id,
        entries,
    } = *catalog;
    out.put_len_u32(custom_tables.len(), "custom table count");

    for ct in custom_tables {
        out.put_str_u16(&ct.name, "table name length");
        out.put_len_u16(ct.columns.len(), "column count");

        for col in &ct.columns {
            out.put_str_u16(col, "column name length");
        }

        out.put_page_link(ct.first_row_page);
        out.put_page_link(ct.last_row_page);
        out.put_u32(ct.num_rows);
    }

    // Trailing optional sections, read only if bytes remain, so older blobs parse.
    out.put_len_u32(content_hashes.len(), "content hash count");

    for (document_id, hash) in content_hashes {
        out.put_u32(document_id.get());
        out.put_u64(*hash);
    }

    // Views: name -> SELECT text.
    out.put_len_u32(views.len(), "view count");

    for view in views {
        out.put_str_u16(&view.name, "view name length");
        out.put_str_u16(&view.sql, "view sql length");
    }

    // Store's tokenizer choice, one tag byte, absent in older blobs.
    out.put_u8(tokenizer.to_u8());

    // Trailing sections, written only if present, so other stores stay
    // byte-identical to older ones. Constraints follow the vector indexes.
    let constrained: Vec<&CustomTableEntry> = custom_tables
        .iter()
        .filter(|t| !t.not_null.is_empty() || !t.unique.is_empty())
        .collect();
    let typed: Vec<&CustomTableEntry> = custom_tables
        .iter()
        .filter(|t| !t.types.is_empty())
        .collect();
    let defaulted: Vec<&CustomTableEntry> = custom_tables
        .iter()
        .filter(|t| !t.defaults.is_empty())
        .collect();
    let indexed: Vec<&CustomTableEntry> = custom_tables
        .iter()
        .filter(|t| !t.indexes.is_empty())
        .collect();
    let implied = entries.iter().map(|e| e.document_id.next()).max();
    let has_next = next_document_id > implied.unwrap_or_default();
    let unique_indexed: Vec<&CustomTableEntry> = indexed
        .iter()
        .copied()
        .filter(|t| t.indexes.iter().any(|i| i.unique))
        .collect();
    let inferred: Vec<&CustomTableEntry> = typed
        .iter()
        .copied()
        .filter(|t| t.types.iter().any(|ty| ty.is_inferred()))
        .collect();
    // A section can only be found if those before it are there.
    let has_unique_indexes = !unique_indexed.is_empty() || !inferred.is_empty();
    let writes_next = has_next || has_unique_indexes;
    let has_indexes = !indexed.is_empty() || writes_next;
    let has_defaults = !defaulted.is_empty() || has_indexes;
    let has_types = !typed.is_empty() || has_defaults;
    let has_constraints = !constrained.is_empty() || has_types;

    if !vector_indexes.is_empty() || has_constraints {
        out.put_len_u32(vector_indexes.len(), "vector index count");

        for vi in vector_indexes {
            for text in [&vi.name, &vi.table, &vi.column] {
                out.put_str_u16(text, "vector index name length");
            }

            out.put_page(vi.first_page);
            out.put_u32(vi.table_rows);
        }
    }

    if has_constraints {
        out.put_len_u32(constrained.len(), "constrained table count");

        for ct in constrained {
            out.put_str_u16(&ct.name, "table name length");
            encode_columns(out, &ct.not_null);
            out.put_len_u16(ct.unique.len(), "unique group count");

            for group in &ct.unique {
                encode_columns(out, group);
            }
        }
    }

    if has_types {
        out.put_len_u32(typed.len(), "typed table count");

        for ct in typed {
            out.put_str_u16(&ct.name, "table name length");
            out.put_len_u16(ct.types.len(), "column type count");

            for ty in &ct.types {
                out.put_u8(match ty {
                    ColumnType::Text => 0,
                    ColumnType::Integer | ColumnType::InferredInteger => 1,
                    ColumnType::Real | ColumnType::InferredReal => 2,
                });
            }
        }
    }

    if has_defaults {
        out.put_len_u32(defaulted.len(), "table with defaults count");

        for ct in defaulted {
            out.put_str_u16(&ct.name, "table name length");
            out.put_len_u16(ct.defaults.len(), "default count");

            for (column, sql) in &ct.defaults {
                out.put_len_u16(*column, "default column");
                out.put_str_u16(sql, "default length");
            }
        }
    }

    if has_indexes {
        out.put_len_u32(indexed.len(), "indexed table count");

        for ct in indexed {
            out.put_str_u16(&ct.name, "table name length");
            out.put_len_u16(ct.indexes.len(), "index count");

            for index in &ct.indexes {
                out.put_str_u16(&index.name, "index name length");
                encode_columns(out, &index.columns);
            }
        }
    }

    if writes_next {
        out.put_u32(next_document_id.get());
    }

    if has_unique_indexes {
        out.put_len_u32(unique_indexed.len(), "table with unique indexes count");

        for ct in unique_indexed {
            out.put_str_u16(&ct.name, "table name length");
            let names: Vec<&str> = ct
                .indexes
                .iter()
                .filter(|i| i.unique)
                .map(|i| i.name.as_str())
                .collect();
            out.put_len_u16(names.len(), "unique index count");

            for name in names {
                out.put_str_u16(name, "index name length");
            }
        }
    }

    if !inferred.is_empty() {
        out.put_len_u32(inferred.len(), "table with inferred types count");

        for ct in inferred {
            out.put_str_u16(&ct.name, "table name length");
            let columns: Vec<usize> = (0..ct.types.len())
                .filter(|&i| ct.types[i].is_inferred())
                .collect();
            encode_columns(out, &columns);
        }
    }
}

fn encode_columns(out: &mut Vec<u8>, columns: &[usize]) {
    out.put_len_u16(columns.len(), "constraint column count");

    for &column in columns {
        out.put_len_u16(column, "constraint column");
    }
}

fn decode_columns(decoder: &mut Decoder<'_>, width: usize) -> Result<Vec<usize>, MqdbError> {
    let count = decoder.read_u16()?;
    let mut columns = Vec::new();

    for _ in 0..count {
        let column = usize::from(decoder.read_u16()?);

        if column >= width {
            return Err(invalid_data("constraint column out of range"));
        }

        columns.push(column);
    }

    Ok(columns)
}

/// The layout of v8, which this build only reads.
#[cfg(test)]
pub fn write_catalog(pf: &mut PageFile, catalog: &CatalogRef) -> Result<(), MqdbError> {
    if pf.num_pages < 2 {
        return Err(invalid_data("catalog start page is missing"));
    }

    check_catalog_encodable(catalog)?;
    let bytes = serialize_catalog(catalog);
    let chunks: Vec<&[u8]> = if bytes.is_empty() {
        vec![&[]]
    } else {
        bytes.chunks(PAGE_BODY_SIZE).collect()
    };

    let mut page_ids = Vec::with_capacity(chunks.len());
    page_ids.push(PageId::new(1));

    for _ in 1..chunks.len() {
        let placeholder = make_page(PageType::Catalog, PageId::new(0), None, &[]);
        let page_id = pf.append_page(&placeholder)?;
        page_ids.push(page_id);
    }

    for (index, chunk) in chunks.iter().enumerate() {
        let page_id = page_ids[index];
        let next_page = page_ids.get(index + 1).copied();
        let page = make_page(PageType::Catalog, page_id, next_page, chunk);
        pf.write_page(page_id, &page)?;
    }

    Ok(())
}

/// Marks a segmented root; sits where the inline layout's entry count would.
const SEGMENTED_MARKER: u32 = u32::MAX;

/// Documents per segment. A commit rewrites only segments whose bytes changed.
const SEGMENT_ENTRIES: usize = 64;

/// A committed document segment (bytes exclude page padding).
#[derive(Debug, Clone, PartialEq)]
pub struct CatalogSegment {
    pub first_page: PageId,
    pub bytes: Vec<u8>,
}

/// Appends `bytes` as a contiguous chain and returns its first page id.
fn append_chain(pf: &mut PageFile, bytes: &[u8]) -> Result<PageId, MqdbError> {
    let chunks: Vec<&[u8]> = if bytes.is_empty() {
        vec![&[]]
    } else {
        bytes.chunks(PAGE_BODY_SIZE).collect()
    };
    let first_page = PageId::new(pf.num_pages);

    for (index, chunk) in chunks.iter().enumerate() {
        let page_id = first_page
            .get()
            .checked_add(
                u32::try_from(index).map_err(|_| invalid_data("catalog page count overflow"))?,
            )
            .map(PageId::new)
            .ok_or_else(|| invalid_data("catalog page id overflow"))?;
        let next_page = if index + 1 < chunks.len() {
            let next = page_id
                .get()
                .checked_add(1)
                .ok_or_else(|| invalid_data("catalog next page overflow"))?;
            Some(PageId::new(next))
        } else {
            None
        };
        let page = make_page(PageType::Catalog, page_id, next_page, chunk);
        let appended = pf.append_page(&page)?;

        if appended != page_id {
            return Err(invalid_data("catalog page allocation was not contiguous"));
        }
    }

    Ok(first_page)
}

/// Appends an immutable catalog and returns its root page and segments. Large
/// catalogs are segmented, and segments unchanged from `previous` are reused.
/// The caller must sync before publishing the root.
pub fn append_catalog(
    pf: &mut PageFile,
    previous: &[CatalogSegment],
    catalog: &CatalogRef,
) -> Result<(PageId, Vec<CatalogSegment>), MqdbError> {
    check_catalog_encodable(catalog)?;
    let entries = catalog.entries;

    if entries.len() <= SEGMENT_ENTRIES {
        let bytes = serialize_catalog(catalog);
        return Ok((append_chain(pf, &bytes)?, Vec::new()));
    }

    let mut hashes: std::collections::HashMap<DocumentId, u64> =
        catalog.content_hashes.iter().copied().collect();
    let mut segments: Vec<CatalogSegment> = Vec::new();

    for (index, chunk) in entries.chunks(SEGMENT_ENTRIES).enumerate() {
        let mut bytes = Vec::new();
        bytes.put_len_u32(chunk.len(), "segment entry count");
        let mut chunk_hashes = Vec::new();

        for entry in chunk {
            encode_entry(&mut bytes, entry);

            if let Some(h) = hashes.remove(&entry.document_id) {
                chunk_hashes.push((entry.document_id, h));
            }
        }

        bytes.put_len_u32(chunk_hashes.len(), "segment hash count");

        for (id, h) in &chunk_hashes {
            bytes.put_u32(id.get());
            bytes.put_u64(*h);
        }

        match previous.get(index) {
            Some(prev) if prev.bytes == bytes => segments.push(prev.clone()),
            _ => {
                let first_page = append_chain(pf, &bytes)?;
                segments.push(CatalogSegment { first_page, bytes });
            }
        }
    }

    // Hashes of ids with no entry stay in the root, in a stable order.
    let mut orphans: Vec<(DocumentId, u64)> = hashes.into_iter().collect();
    orphans.sort_unstable();

    let mut root = Vec::new();
    root.put_u32(SEGMENTED_MARKER);
    root.put_len_u32(segments.len(), "catalog segment count");

    for seg in &segments {
        root.put_page(seg.first_page);
    }

    serialize_tail(
        &mut root,
        &CatalogRef {
            content_hashes: &orphans,
            ..*catalog
        },
    );
    Ok((append_chain(pf, &root)?, segments))
}

/// Catalog fingerprint recorded in the redo log. For a segmented root it also
/// covers every segment's bytes.
pub(crate) fn catalog_fingerprint(
    pf: &mut PageFile,
    root: PageId,
) -> Result<CatalogDigest, MqdbError> {
    use sha2::{Digest, Sha256};
    let first = pf.read_page(root)?;
    let count = u32::from_le_bytes(
        first[PAGE_HEADER_SIZE..PAGE_HEADER_SIZE + 4]
            .try_into()
            .expect("4 bytes"),
    );
    if count != SEGMENTED_MARKER {
        return Ok(CatalogDigest::new(crate::wal::digest(&first)));
    }

    let root_bytes = read_chain(pf, root)?;
    let mut decoder = Decoder::new(&root_bytes);
    decoder.read_u32()?;
    let seg_count = decoder.read_u32()?;
    let mut hasher = Sha256::new();
    hasher.update(b"mqdb-segmented-catalog");
    hasher.update((root_bytes.len() as u64).to_le_bytes());
    hasher.update(&root_bytes);

    for _ in 0..seg_count {
        let seg = read_chain(pf, decoder.read_page()?)?;
        hasher.update((seg.len() as u64).to_le_bytes());
        hasher.update(&seg);
    }

    let d = hasher.finalize();
    Ok(CatalogDigest::new(leading_u64(&d)))
}

pub fn read_catalog(pf: &mut PageFile) -> Result<CatalogData, MqdbError> {
    if pf.num_pages < 2 {
        return Err(invalid_data("catalog start page is missing"));
    }

    read_catalog_from(pf, PageId::new(1))
}

fn read_chain(pf: &mut PageFile, start_page: PageId) -> Result<Vec<u8>, MqdbError> {
    let mut bytes = Vec::new();
    let mut page_id = start_page;
    let mut visited = HashSet::new();

    loop {
        if !visited.insert(page_id) {
            return Err(invalid_data("catalog page chain contains a cycle"));
        }

        let page = pf.read_page(page_id)?;
        let PageHeader {
            page_type,
            page_id: stored_page_id,
            next_page,
            ..
        } = parse_page_header(&page);
        if page_type != PageType::Catalog {
            return Err(invalid_data(format!(
                "page {page_id} is not a catalog page"
            )));
        }

        if stored_page_id != page_id {
            return Err(invalid_data(format!(
                "catalog page header mismatch: expected {page_id}, found {stored_page_id}"
            )));
        }

        bytes.extend_from_slice(&page[PAGE_HEADER_SIZE..]);

        let Some(next) = next_page else {
            break;
        };
        page_id = next;
    }

    Ok(bytes)
}

fn read_catalog_from(pf: &mut PageFile, start_page: PageId) -> Result<CatalogData, MqdbError> {
    read_catalog_segments(pf, start_page).map(|(data, _)| data)
}

/// Reads the catalog chain rooted at `start_page`, also returning the document segments the root
/// references so the writer can reuse them.
pub fn read_catalog_segments(
    pf: &mut PageFile,
    start_page: PageId,
) -> Result<(CatalogData, Vec<CatalogSegment>), MqdbError> {
    let packed = pf.version.has_packed_records();
    let bytes = read_chain(pf, start_page)?;
    let mut decoder = Decoder::new(&bytes);
    let documents = decode_documents(pf, &mut decoder, packed)?;
    let mut custom_tables = decode_custom_tables(&mut decoder)?;
    let content_hashes = decode_content_hashes(&mut decoder, documents.hashes)?;
    let views = decode_views(&mut decoder)?;
    let tokenizer = TokenizerKind::from_u8(decoder.read_u8()?)?;
    let vector_indexes = decode_vector_indexes(&mut decoder)?;

    // Absent sections read as zero from the page padding.
    decode_constraints(&mut decoder, &mut custom_tables)?;
    decode_column_types(&mut decoder, &mut custom_tables)?;
    decode_defaults(&mut decoder, &mut custom_tables)?;
    decode_indexes(&mut decoder, &mut custom_tables)?;
    let next_document_id = DocumentId::new(if decoder.remaining() >= 4 {
        decoder.read_u32()?
    } else {
        0
    });
    decode_unique_indexes(&mut decoder, &mut custom_tables)?;
    decode_inferred_types(&mut decoder, &mut custom_tables)?;

    Ok((
        CatalogData {
            entries: documents.entries,
            custom_tables,
            content_hashes,
            views,
            tokenizer,
            vector_indexes,
            next_document_id,
        },
        documents.segments,
    ))
}

#[derive(Default)]
struct DecodedDocuments {
    entries: Vec<CatalogEntry>,
    hashes: Vec<(DocumentId, u64)>,
    segments: Vec<CatalogSegment>,
}

fn decode_documents(
    pf: &mut PageFile,
    decoder: &mut Decoder<'_>,
    packed: bool,
) -> Result<DecodedDocuments, MqdbError> {
    let entry_count = decoder.read_u32()?;
    let mut out = DecodedDocuments::default();

    if entry_count != SEGMENTED_MARKER {
        let entry_count = usize::try_from(entry_count)
            .map_err(|_| invalid_data("catalog entry count exceeds usize range"))?;
        out.entries.reserve(entry_count.min(decoder.remaining()));

        for _ in 0..entry_count {
            out.entries.push(decode_entry(decoder, packed)?);
        }

        return Ok(out);
    }

    let seg_count = decoder.read_count_u32("catalog segment count")?;
    let mut pages = Vec::new();

    for _ in 0..seg_count {
        pages.push(decoder.read_page()?);
    }

    for first_page in pages {
        let seg_bytes = read_chain(pf, first_page)?;
        let mut seg = Decoder::new(&seg_bytes);
        let count = seg.read_u32()?;

        for _ in 0..count {
            out.entries.push(decode_entry(&mut seg, packed)?);
        }

        let hash_count = seg.read_u32()?;

        for _ in 0..hash_count {
            out.hashes
                .push((DocumentId::new(seg.read_u32()?), seg.read_u64()?));
        }

        let used = seg.position();
        out.segments.push(CatalogSegment {
            first_page,
            bytes: seg_bytes[..used].to_vec(),
        });
    }

    Ok(out)
}

fn decode_custom_tables(decoder: &mut Decoder<'_>) -> Result<Vec<CustomTableEntry>, MqdbError> {
    let count = decoder.read_count_u32("custom table count")?;
    let mut tables = Vec::with_capacity(count.min(decoder.remaining()));

    for _ in 0..count {
        let name = decoder.read_str_u16()?;
        let num_cols = usize::from(decoder.read_u16()?);
        let mut columns = Vec::with_capacity(num_cols);

        for _ in 0..num_cols {
            columns.push(decoder.read_str_u16()?);
        }

        let first_row_page = decoder.read_page_link()?;
        let last_row_page = decoder.read_page_link()?;
        let num_rows = decoder.read_u32()?;
        tables.push(CustomTableEntry {
            name,
            columns,
            first_row_page,
            last_row_page,
            num_rows,
            not_null: vec![],
            unique: vec![],
            types: vec![],
            defaults: vec![],
            indexes: vec![],
        });
    }

    Ok(tables)
}

fn decode_content_hashes(
    decoder: &mut Decoder<'_>,
    mut from_segments: Vec<(DocumentId, u64)>,
) -> Result<Vec<(DocumentId, u64)>, MqdbError> {
    let count = decoder.read_count_u32("content hash count")?;
    let mut hashes = Vec::with_capacity(count.min(decoder.remaining()));

    for _ in 0..count {
        let document_id = DocumentId::new(decoder.read_u32()?);
        let hash = decoder.read_u64()?;
        hashes.push((document_id, hash));
    }

    if from_segments.is_empty() {
        return Ok(hashes);
    }

    from_segments.extend(hashes);
    Ok(from_segments)
}

fn decode_views(decoder: &mut Decoder<'_>) -> Result<Vec<ViewEntry>, MqdbError> {
    let count = decoder.read_count_u32("view count")?;
    let mut views = Vec::with_capacity(count.min(decoder.remaining()));

    for _ in 0..count {
        let name = decoder.read_str_u16()?;
        let sql = decoder.read_str_u16()?;
        views.push(ViewEntry { name, sql });
    }

    Ok(views)
}

fn decode_vector_indexes(decoder: &mut Decoder<'_>) -> Result<Vec<VectorIndexEntry>, MqdbError> {
    let mut indexes = Vec::new();

    if decoder.remaining() >= 4 {
        let count = decoder.read_count_u32("vector index count")?;

        for _ in 0..count {
            let name = decoder.read_str_u16()?;
            let table = decoder.read_str_u16()?;
            let column = decoder.read_str_u16()?;
            let first_page = decoder.read_page()?;
            let table_rows = decoder.read_u32()?;
            indexes.push(VectorIndexEntry {
                name,
                table,
                column,
                first_page,
                table_rows,
            });
        }
    }

    Ok(indexes)
}

fn decode_per_table(
    decoder: &mut Decoder<'_>,
    tables: &mut [CustomTableEntry],
    unknown_table: &str,
    mut read: impl FnMut(&mut Decoder<'_>, &mut CustomTableEntry) -> Result<(), MqdbError>,
) -> Result<(), MqdbError> {
    if decoder.remaining() < 4 {
        return Ok(());
    }

    for _ in 0..decoder.read_u32()? {
        let name = decoder.read_str_u16()?;
        let table = tables
            .iter_mut()
            .find(|t| t.name == name)
            .ok_or_else(|| invalid_data(unknown_table))?;
        read(decoder, table)?;
    }

    Ok(())
}

fn decode_constraints(
    decoder: &mut Decoder<'_>,
    tables: &mut [CustomTableEntry],
) -> Result<(), MqdbError> {
    let unknown = "constraints name an unknown table";

    decode_per_table(decoder, tables, unknown, |decoder, table| {
        let width = table.columns.len();
        table.not_null = decode_columns(decoder, width)?;

        for _ in 0..decoder.read_u16()? {
            table.unique.push(decode_columns(decoder, width)?);
        }

        Ok(())
    })
}

fn decode_column_types(
    decoder: &mut Decoder<'_>,
    tables: &mut [CustomTableEntry],
) -> Result<(), MqdbError> {
    let unknown = "column types name an unknown table";

    decode_per_table(decoder, tables, unknown, |decoder, table| {
        if usize::from(decoder.read_u16()?) != table.columns.len() {
            return Err(invalid_data("column type count differs from the columns"));
        }

        for _ in 0..table.columns.len() {
            table.types.push(match decoder.read_u8()? {
                0 => ColumnType::Text,
                1 => ColumnType::Integer,
                2 => ColumnType::Real,
                // Only written by development builds before the inferred types section.
                3 => ColumnType::InferredInteger,
                4 => ColumnType::InferredReal,
                _ => return Err(invalid_data("unknown column type")),
            });
        }

        Ok(())
    })
}

fn decode_defaults(
    decoder: &mut Decoder<'_>,
    tables: &mut [CustomTableEntry],
) -> Result<(), MqdbError> {
    let unknown = "defaults name an unknown table";

    decode_per_table(decoder, tables, unknown, |decoder, table| {
        for _ in 0..decoder.read_u16()? {
            let column = usize::from(decoder.read_u16()?);

            if column >= table.columns.len() {
                return Err(invalid_data("default column out of range"));
            }

            table.defaults.push((column, decoder.read_str_u16()?));
        }

        Ok(())
    })
}

fn decode_indexes(
    decoder: &mut Decoder<'_>,
    tables: &mut [CustomTableEntry],
) -> Result<(), MqdbError> {
    let unknown = "indexes name an unknown table";

    decode_per_table(decoder, tables, unknown, |decoder, table| {
        for _ in 0..decoder.read_u16()? {
            let name = decoder.read_str_u16()?;
            let columns = decode_columns(decoder, table.columns.len())?;

            if columns.is_empty() {
                return Err(invalid_data("an index has no columns"));
            }

            table.indexes.push(TableIndex {
                name,
                columns,
                unique: false,
            });
        }

        Ok(())
    })
}

fn decode_unique_indexes(
    decoder: &mut Decoder<'_>,
    tables: &mut [CustomTableEntry],
) -> Result<(), MqdbError> {
    let unknown = "unique indexes name an unknown table";

    decode_per_table(decoder, tables, unknown, |decoder, table| {
        for _ in 0..decoder.read_u16()? {
            let name = decoder.read_str_u16()?;
            let index = table
                .indexes
                .iter_mut()
                .find(|i| i.name == name)
                .ok_or_else(|| invalid_data("an unknown index is unique"))?;
            index.unique = true;
        }

        Ok(())
    })
}

fn decode_inferred_types(
    decoder: &mut Decoder<'_>,
    tables: &mut [CustomTableEntry],
) -> Result<(), MqdbError> {
    let unknown = "inferred types name an unknown table";

    decode_per_table(decoder, tables, unknown, |decoder, table| {
        for column in decode_columns(decoder, table.columns.len())? {
            let ty = table
                .types
                .get_mut(column)
                .ok_or_else(|| invalid_data("an inferred column has no type"))?;
            *ty = ty
                .inferred()
                .ok_or_else(|| invalid_data("an inferred column is not numeric"))?;
        }

        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::page::{PageFile, PageType, make_page};
    use crate::storage::testutil::test_file_path;

    fn packed(page: u32) -> BlobRef {
        BlobRef::Packed {
            page: PageId::new(page),
            offset: 40,
            len: 100,
        }
    }

    #[test]
    fn write_then_read_catalog_round_trips_content_hashes() {
        let path = test_file_path("hash-round-trip");
        let _ = std::fs::remove_file(&path);

        let entry = CatalogEntry {
            document_id: DocumentId::new(1),
            path: Some("a.md".to_string()),
            blocks_at: Some(packed(1)),
            num_blocks: 2,
            zone_map_bytes: vec![],
            index_at: None,
        };
        let hashes = vec![
            (DocumentId::new(1), 0xDEAD_BEEFu64),
            (DocumentId::new(2), 42u64),
        ];

        let mut pf = PageFile::create(&path).unwrap();
        // Reserve page 1 the same way `Storage::create` does.
        let placeholder = make_page(PageType::Catalog, PageId::new(1), None, &0u32.to_le_bytes());
        pf.append_page(&placeholder).unwrap();
        write_catalog(
            &mut pf,
            &CatalogRef {
                entries: std::slice::from_ref(&entry),
                content_hashes: &hashes,
                ..Default::default()
            },
        )
        .unwrap();
        pf.sync_all().unwrap();
        drop(pf);

        let mut reopened = PageFile::open(&path).unwrap();
        let CatalogData {
            entries,
            custom_tables,
            content_hashes: read_hashes,
            views,
            tokenizer,
            ..
        } = read_catalog(&mut reopened).unwrap();

        assert_eq!(entries, vec![entry]);
        assert!(custom_tables.is_empty());
        assert!(views.is_empty());
        let mut read_hashes = read_hashes;
        read_hashes.sort();
        let mut expected = hashes;
        expected.sort();
        assert_eq!(read_hashes, expected);
        assert_eq!(tokenizer, TokenizerKind::Word);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn write_then_read_catalog_round_trips_views() {
        let path = test_file_path("views-round-trip");
        let _ = std::fs::remove_file(&path);

        let entry = CatalogEntry {
            document_id: DocumentId::new(1),
            path: Some("a.md".to_string()),
            blocks_at: Some(packed(1)),
            num_blocks: 2,
            zone_map_bytes: vec![],
            index_at: None,
        };
        let views = vec![
            ViewEntry {
                name: "headings".to_string(),
                sql: "SELECT content FROM blocks WHERE block_type = 'heading'".to_string(),
            },
            ViewEntry {
                name: "empty_view".to_string(),
                sql: "SELECT 1".to_string(),
            },
        ];

        let mut pf = PageFile::create(&path).unwrap();
        let placeholder = make_page(PageType::Catalog, PageId::new(1), None, &0u32.to_le_bytes());
        pf.append_page(&placeholder).unwrap();
        write_catalog(
            &mut pf,
            &CatalogRef {
                entries: std::slice::from_ref(&entry),
                views: &views,
                ..Default::default()
            },
        )
        .unwrap();
        pf.sync_all().unwrap();
        drop(pf);

        let mut reopened = PageFile::open(&path).unwrap();
        let CatalogData {
            entries,
            custom_tables,
            content_hashes,
            views: read_views,
            tokenizer,
            ..
        } = read_catalog(&mut reopened).unwrap();

        assert_eq!(entries, vec![entry]);
        assert!(custom_tables.is_empty());
        assert!(content_hashes.is_empty());
        assert_eq!(read_views, views);
        assert_eq!(tokenizer, TokenizerKind::Word);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn write_then_read_catalog_round_trips_tokenizer_kind() {
        for kind in [
            TokenizerKind::Word,
            TokenizerKind::Bigram,
            TokenizerKind::Trigram,
        ] {
            let path = test_file_path("tokenizer-round-trip");
            let _ = std::fs::remove_file(&path);

            let entry = CatalogEntry {
                document_id: DocumentId::new(1),
                path: Some("a.md".to_string()),
                blocks_at: Some(packed(1)),
                num_blocks: 2,
                zone_map_bytes: vec![],
                index_at: None,
            };

            let mut pf = PageFile::create(&path).unwrap();
            let placeholder =
                make_page(PageType::Catalog, PageId::new(1), None, &0u32.to_le_bytes());
            pf.append_page(&placeholder).unwrap();
            write_catalog(
                &mut pf,
                &CatalogRef {
                    entries: std::slice::from_ref(&entry),
                    tokenizer: kind,
                    ..Default::default()
                },
            )
            .unwrap();
            pf.sync_all().unwrap();
            drop(pf);

            let mut reopened = PageFile::open(&path).unwrap();
            let CatalogData {
                tokenizer: read_kind,
                ..
            } = read_catalog(&mut reopened).unwrap();
            assert_eq!(read_kind, kind);

            let _ = std::fs::remove_file(&path);
        }
    }
}

#[cfg(test)]
mod segment_tests {
    use super::*;

    fn packed(page: u32) -> BlobRef {
        BlobRef::Packed {
            page: PageId::new(page),
            offset: 40,
            len: 100,
        }
    }

    fn entry(id: u32) -> CatalogEntry {
        CatalogEntry {
            document_id: DocumentId::new(id),
            path: Some(format!("doc-{id}.md")),
            blocks_at: Some(packed(id + 10)),
            num_blocks: 3,
            zone_map_bytes: vec![7; 40],
            index_at: None,
        }
    }

    fn new_file(name: &str) -> (PageFile, std::path::PathBuf) {
        let path =
            std::env::temp_dir().join(format!("mqdb-seg-{name}-{}.mq-db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        (PageFile::create(&path).unwrap(), path)
    }

    #[test]
    fn unchanged_segments_are_reused_and_round_trip() {
        let (mut pf, path) = new_file("reuse");
        let entries: Vec<_> = (0..1000).map(entry).collect();
        let hashes: Vec<_> = (0..1000u32)
            .map(|i| (DocumentId::new(i), u64::from(i) * 3))
            .collect();
        let t = TokenizerKind::Word;

        let (root, segs) = append_catalog(
            &mut pf,
            &[],
            &CatalogRef {
                entries: &entries,
                content_hashes: &hashes,
                tokenizer: t,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(segs.len() > 1);
        let (data, read_segs) = read_catalog_segments(&mut pf, root).unwrap();
        assert_eq!(data.entries, entries);
        let mut got = data.content_hashes.clone();
        got.sort_unstable();
        assert_eq!(got, hashes);
        assert_eq!(read_segs, segs);

        // Append one document: only the last segment and the root are written.
        let mut more = entries.clone();
        more.push(entry(1000));
        let before = pf.num_pages;
        let (root2, segs2) = append_catalog(
            &mut pf,
            &segs,
            &CatalogRef {
                entries: &more,
                content_hashes: &hashes,
                tokenizer: t,
                ..Default::default()
            },
        )
        .unwrap();
        let written = pf.num_pages - before;
        assert!(
            written <= 4,
            "wrote {written} pages for one appended document"
        );
        assert_eq!(
            read_catalog_segments(&mut pf, root2).unwrap().0.entries,
            more
        );
        assert_eq!(segs2[0], segs[0]);

        // Change one document in the middle: one segment is rewritten.
        let mut edited = more.clone();
        edited[500].num_blocks = 9;
        let before = pf.num_pages;
        let (root3, _) = append_catalog(
            &mut pf,
            &segs2,
            &CatalogRef {
                entries: &edited,
                content_hashes: &hashes,
                tokenizer: t,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(pf.num_pages - before <= 4);
        assert_eq!(
            read_catalog_segments(&mut pf, root3).unwrap().0.entries,
            edited
        );

        drop(pf);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn orphan_hashes_survive_segmented_layout() {
        let (mut pf, path) = new_file("orphan");
        let entries: Vec<_> = (0..200).map(entry).collect();
        let hashes = vec![(DocumentId::new(5), 1u64), (DocumentId::new(9999), 2)];
        let (root, _) = append_catalog(
            &mut pf,
            &[],
            &CatalogRef {
                entries: &entries,
                content_hashes: &hashes,
                ..Default::default()
            },
        )
        .unwrap();
        let mut got = read_catalog_segments(&mut pf, root)
            .unwrap()
            .0
            .content_hashes;
        got.sort_unstable();
        assert_eq!(got, hashes);
        drop(pf);
        let _ = std::fs::remove_file(&path);
    }
}

/// The bytes of the catalog, pinned for a fixed input. A change here is a change to
/// the file format; see `storage::tests::golden`.
#[cfg(test)]
mod golden {
    use super::*;
    use crate::storage::testutil::{cleanup, test_file_path};

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn page(n: u32) -> PageId {
        PageId::new(n)
    }

    fn fixed_catalog() -> CatalogData {
        CatalogData {
            entries: vec![
                CatalogEntry {
                    document_id: DocumentId::new(1),
                    path: Some("a.md".to_string()),
                    blocks_at: Some(BlobRef::Packed {
                        page: page(3),
                        offset: 0,
                        len: 70,
                    }),
                    num_blocks: 2,
                    zone_map_bytes: vec![9, 8],
                    index_at: Some(BlobRef::Packed {
                        page: page(3),
                        offset: 70,
                        len: 90,
                    }),
                },
                CatalogEntry {
                    document_id: DocumentId::new(2),
                    path: None,
                    blocks_at: None,
                    num_blocks: 0,
                    zone_map_bytes: vec![],
                    index_at: None,
                },
            ],
            custom_tables: vec![CustomTableEntry {
                name: "t".to_string(),
                columns: vec!["id".to_string(), "name".to_string()],
                first_row_page: Some(page(6)),
                last_row_page: Some(page(6)),
                num_rows: 4,
                not_null: vec![0],
                unique: vec![vec![0, 1]],
                types: vec![],
                defaults: vec![],
                indexes: vec![],
            }],
            content_hashes: vec![(DocumentId::new(1), 0x0102_0304_0506_0708)],
            views: vec![ViewEntry {
                name: "v".to_string(),
                sql: "SELECT 1".to_string(),
            }],
            tokenizer: TokenizerKind::Bigram,
            vector_indexes: vec![VectorIndexEntry {
                name: "ix".to_string(),
                table: "t".to_string(),
                column: "name".to_string(),
                first_page: page(8),
                table_rows: 4,
            }],
            next_document_id: DocumentId::new(0),
        }
    }

    fn borrowed(data: &CatalogData) -> CatalogRef<'_> {
        CatalogRef {
            entries: &data.entries,
            custom_tables: &data.custom_tables,
            content_hashes: &data.content_hashes,
            views: &data.views,
            tokenizer: data.tokenizer,
            vector_indexes: &data.vector_indexes,
            next_document_id: data.next_document_id,
        }
    }

    #[test]
    fn inline_catalog() {
        let data = fixed_catalog();
        assert_eq!(
            hex(&serialize_catalog(&borrowed(&data))),
            "0200000001000000010400612e6d6403000000000046000000020000000200000009080300000046005a0000000200000000000000000000000000000000000000000100000001007402000200696404006e616d650600000006000000040000000100000001000000080706050403020101000000010076080053454c454354203101010000000200697801007404006e616d65080000000400000001000000010074010000000100020000000100"
        );
    }

    /// Inferred types only add a section at the end, so v10 readers without it open the file.
    #[test]
    fn inferred_types_only_append_a_section() {
        let mut data = fixed_catalog();
        // Makes the declared catalog write every earlier section too.
        data.custom_tables[0].indexes = vec![TableIndex {
            name: "u".to_string(),
            columns: vec![0, 1],
            unique: true,
        }];
        data.custom_tables[0].types = vec![ColumnType::Integer, ColumnType::Real];
        let declared = hex(&serialize_catalog(&borrowed(&data)));

        data.custom_tables[0].types = vec![ColumnType::InferredInteger, ColumnType::InferredReal];
        let inferred = hex(&serialize_catalog(&borrowed(&data)));

        assert_eq!(
            inferred.strip_prefix(&declared),
            Some("01000000010074020000000100")
        );
    }

    /// Some development builds wrote inferred types as column type tags 3 and 4.
    #[test]
    fn reads_inferred_type_tags() {
        let mut data = fixed_catalog();
        data.custom_tables[0].types = vec![ColumnType::Integer, ColumnType::Real];
        let mut bytes = serialize_catalog(&borrowed(&data));
        let section = [1, 0, b't', 2, 0, 1, 2];
        let at = bytes
            .windows(section.len())
            .position(|w| w == section)
            .unwrap();
        bytes[at + 5..at + 7].copy_from_slice(&[3, 4]);

        let path = test_file_path("golden-inferred-tags");
        cleanup(&path);
        let mut pf = PageFile::create(&path).unwrap();
        let root = append_chain(&mut pf, &bytes).unwrap();
        let read = read_catalog_from(&mut pf, root).unwrap();
        cleanup(&path);

        assert_eq!(
            read.custom_tables[0].types,
            [ColumnType::InferredInteger, ColumnType::InferredReal]
        );
    }

    /// Past [`SEGMENT_ENTRIES`] documents the root holds only the segments' pages.
    #[test]
    fn segmented_root() {
        let entries: Vec<CatalogEntry> = (0..=SEGMENT_ENTRIES as u32)
            .map(|document_id| CatalogEntry {
                document_id: DocumentId::new(document_id),
                path: None,
                blocks_at: None,
                num_blocks: 0,
                zone_map_bytes: vec![],
                index_at: None,
            })
            .collect();
        let path = test_file_path("golden-segmented");
        cleanup(&path);
        let mut pf = PageFile::create(&path).unwrap();
        pf.append_page(&make_page(PageType::Catalog, page(1), None, &[]))
            .unwrap();
        let (root, segments) = append_catalog(
            &mut pf,
            &[],
            &CatalogRef {
                entries: &entries,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(segments.len(), 2);
        let root_bytes = read_chain(&mut pf, root).unwrap();
        // Padding follows the root's real bytes; the tail here is 13 bytes.
        let (head, segment_count, segment_pages, tail) = (4, 4, 2 * 4, 13);
        let used = head + segment_count + segment_pages + tail;
        assert_eq!(
            hex(&root_bytes[..used]),
            "ffffffff02000000020000000300000000000000000000000000000000"
        );
        cleanup(&path);
    }
}
