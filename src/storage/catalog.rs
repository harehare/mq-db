use std::collections::HashSet;

use crate::{
    error::MqdbError,
    indexes::TokenizerKind,
    storage::page::{
        PAGE_BODY_SIZE, PAGE_HEADER_SIZE, PAGE_TYPE_CATALOG, PageFile, PageHeader, PageId,
        make_page, parse_page_header,
    },
};

#[derive(Debug, Clone, PartialEq)]
pub struct CatalogEntry {
    pub document_id: u32,
    pub path: Option<String>,
    pub first_block_page: Option<PageId>,
    pub num_blocks: u32,
    pub zone_map_bytes: Vec<u8>,
    /// First page of the persisted secondary index chain, if stored.
    pub index_start_page: Option<PageId>,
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
    /// Rows the table had when the index was built. A different count later
    /// means the table changed and the index is stale.
    pub table_rows: u32,
}

/// Everything a catalog commit holds, borrowed from the caller for writing.
#[derive(Debug, Clone, Copy, Default)]
pub struct CatalogRef<'a> {
    pub entries: &'a [CatalogEntry],
    pub custom_tables: &'a [CustomTableEntry],
    /// `(document id, content hash)` pairs used to skip unchanged documents.
    pub content_hashes: &'a [(u32, u64)],
    pub views: &'a [ViewEntry],
    pub tokenizer: TokenizerKind,
    pub vector_indexes: &'a [VectorIndexEntry],
}

/// A catalog read from a page file; see [`CatalogRef`] for the fields.
#[derive(Debug, Clone, PartialEq)]
pub struct CatalogData {
    pub entries: Vec<CatalogEntry>,
    pub custom_tables: Vec<CustomTableEntry>,
    pub content_hashes: Vec<(u32, u64)>,
    pub views: Vec<ViewEntry>,
    pub tokenizer: TokenizerKind,
    pub vector_indexes: Vec<VectorIndexEntry>,
}

fn invalid_data(message: impl Into<String>) -> MqdbError {
    MqdbError::Storage(message.into())
}

fn as_u16(value: usize, field: &str) -> u16 {
    u16::try_from(value).unwrap_or_else(|_| panic!("{field} exceeds u16 range"))
}

fn as_u32(value: usize, field: &str) -> u32 {
    u32::try_from(value).unwrap_or_else(|_| panic!("{field} exceeds u32 range"))
}

struct Decoder<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Decoder<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn read_exact(&mut self, len: usize) -> Result<&'a [u8], MqdbError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| invalid_data("byte offset overflow"))?;
        if end > self.data.len() {
            return Err(invalid_data("unexpected end of catalog data"));
        }
        let bytes = &self.data[self.pos..end];
        self.pos = end;
        Ok(bytes)
    }

    fn read_u8(&mut self) -> Result<u8, MqdbError> {
        Ok(self.read_exact(1)?[0])
    }

    fn read_u16(&mut self) -> Result<u16, MqdbError> {
        let bytes: [u8; 2] = self
            .read_exact(2)?
            .try_into()
            .map_err(|_| invalid_data("failed to read u16"))?;
        Ok(u16::from_le_bytes(bytes))
    }

    fn read_u32(&mut self) -> Result<u32, MqdbError> {
        let bytes: [u8; 4] = self
            .read_exact(4)?
            .try_into()
            .map_err(|_| invalid_data("failed to read u32"))?;
        Ok(u32::from_le_bytes(bytes))
    }

    fn read_u64(&mut self) -> Result<u64, MqdbError> {
        let bytes: [u8; 8] = self
            .read_exact(8)?
            .try_into()
            .map_err(|_| invalid_data("failed to read u64"))?;
        Ok(u64::from_le_bytes(bytes))
    }

    fn read_string_u16(&mut self) -> Result<String, MqdbError> {
        let len = usize::from(self.read_u16()?);
        let bytes = self.read_exact(len)?;
        String::from_utf8(bytes.to_vec())
            .map_err(|e| invalid_data(format!("invalid catalog string UTF-8: {e}")))
    }

    fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }
}

fn encode_entry(out: &mut Vec<u8>, entry: &CatalogEntry) {
    out.extend_from_slice(&entry.document_id.to_le_bytes());
    match &entry.path {
        Some(path) => {
            out.push(1);
            out.extend_from_slice(&as_u16(path.len(), "catalog path length").to_le_bytes());
            out.extend_from_slice(path.as_bytes());
        }
        None => out.push(0),
    }
    out.extend_from_slice(&PageId::raw_link(entry.first_block_page).to_le_bytes());
    out.extend_from_slice(&entry.num_blocks.to_le_bytes());
    out.extend_from_slice(&as_u32(entry.zone_map_bytes.len(), "zone map length").to_le_bytes());
    out.extend_from_slice(&entry.zone_map_bytes);
    out.extend_from_slice(&PageId::raw_link(entry.index_start_page).to_le_bytes());
}

fn decode_entry(decoder: &mut Decoder<'_>) -> Result<CatalogEntry, MqdbError> {
    let document_id = decoder.read_u32()?;
    let path = match decoder.read_u8()? {
        0 => None,
        1 => Some(decoder.read_string_u16()?),
        value => return Err(invalid_data(format!("invalid path presence tag: {value}"))),
    };
    let first_block_page = PageId::link(decoder.read_u32()?);
    let num_blocks = decoder.read_u32()?;
    let zone_map_len = usize::try_from(decoder.read_u32()?)
        .map_err(|_| invalid_data("zone map length exceeds usize range"))?;
    let zone_map_bytes = decoder.read_exact(zone_map_len)?.to_vec();
    let index_start_page = PageId::link(decoder.read_u32()?);
    Ok(CatalogEntry {
        document_id,
        path,
        first_block_page,
        num_blocks,
        zone_map_bytes,
        index_start_page,
    })
}

fn serialize_catalog(catalog: &CatalogRef) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&as_u32(catalog.entries.len(), "catalog entry count").to_le_bytes());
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
        ..
    } = *catalog;
    out.extend_from_slice(&as_u32(custom_tables.len(), "custom table count").to_le_bytes());
    for ct in custom_tables {
        out.extend_from_slice(&as_u16(ct.name.len(), "table name length").to_le_bytes());
        out.extend_from_slice(ct.name.as_bytes());
        out.extend_from_slice(&as_u16(ct.columns.len(), "column count").to_le_bytes());
        for col in &ct.columns {
            out.extend_from_slice(&as_u16(col.len(), "column name length").to_le_bytes());
            out.extend_from_slice(col.as_bytes());
        }
        out.extend_from_slice(&PageId::raw_link(ct.first_row_page).to_le_bytes());
        out.extend_from_slice(&PageId::raw_link(ct.last_row_page).to_le_bytes());
        out.extend_from_slice(&ct.num_rows.to_le_bytes());
    }

    // Trailing optional sections, read only if bytes remain, so older blobs parse.
    out.extend_from_slice(&as_u32(content_hashes.len(), "content hash count").to_le_bytes());
    for (document_id, hash) in content_hashes {
        out.extend_from_slice(&document_id.to_le_bytes());
        out.extend_from_slice(&hash.to_le_bytes());
    }

    // Views: name -> SELECT text.
    out.extend_from_slice(&as_u32(views.len(), "view count").to_le_bytes());
    for view in views {
        out.extend_from_slice(&as_u16(view.name.len(), "view name length").to_le_bytes());
        out.extend_from_slice(view.name.as_bytes());
        out.extend_from_slice(&as_u16(view.sql.len(), "view sql length").to_le_bytes());
        out.extend_from_slice(view.sql.as_bytes());
    }

    // Store's tokenizer choice, one tag byte, absent in older blobs.
    out.push(tokenizer.to_u8());

    // Trailing sections, written only if present, so other stores stay
    // byte-identical to older ones. Constraints follow the vector indexes.
    let constrained: Vec<&CustomTableEntry> = custom_tables
        .iter()
        .filter(|t| !t.not_null.is_empty() || !t.unique.is_empty())
        .collect();
    if !vector_indexes.is_empty() || !constrained.is_empty() {
        out.extend_from_slice(&as_u32(vector_indexes.len(), "vector index count").to_le_bytes());
        for vi in vector_indexes {
            for text in [&vi.name, &vi.table, &vi.column] {
                out.extend_from_slice(
                    &as_u16(text.len(), "vector index name length").to_le_bytes(),
                );
                out.extend_from_slice(text.as_bytes());
            }
            out.extend_from_slice(&vi.first_page.get().to_le_bytes());
            out.extend_from_slice(&vi.table_rows.to_le_bytes());
        }
    }
    if !constrained.is_empty() {
        out.extend_from_slice(&as_u32(constrained.len(), "constrained table count").to_le_bytes());
        for ct in constrained {
            out.extend_from_slice(&as_u16(ct.name.len(), "table name length").to_le_bytes());
            out.extend_from_slice(ct.name.as_bytes());
            encode_columns(out, &ct.not_null);
            out.extend_from_slice(&as_u16(ct.unique.len(), "unique group count").to_le_bytes());
            for group in &ct.unique {
                encode_columns(out, group);
            }
        }
    }
}

fn encode_columns(out: &mut Vec<u8>, columns: &[usize]) {
    out.extend_from_slice(&as_u16(columns.len(), "constraint column count").to_le_bytes());
    for &column in columns {
        out.extend_from_slice(&as_u16(column, "constraint column").to_le_bytes());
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

pub fn write_catalog(pf: &mut PageFile, catalog: &CatalogRef) -> Result<(), MqdbError> {
    if pf.num_pages < 2 {
        return Err(invalid_data("catalog start page is missing"));
    }

    let bytes = serialize_catalog(catalog);
    let chunks: Vec<&[u8]> = if bytes.is_empty() {
        vec![&[]]
    } else {
        bytes.chunks(PAGE_BODY_SIZE).collect()
    };

    let mut page_ids = Vec::with_capacity(chunks.len());
    page_ids.push(PageId::new(1));

    for _ in 1..chunks.len() {
        let placeholder = make_page(PAGE_TYPE_CATALOG, PageId::new(0), None, &[]);
        let page_id = pf.append_page(&placeholder)?;
        page_ids.push(page_id);
    }

    for (index, chunk) in chunks.iter().enumerate() {
        let page_id = page_ids[index];
        let next_page = page_ids.get(index + 1).copied();
        let page = make_page(PAGE_TYPE_CATALOG, page_id, next_page, chunk);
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
        let page = make_page(PAGE_TYPE_CATALOG, page_id, next_page, chunk);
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
    let entries = catalog.entries;
    if entries.len() <= SEGMENT_ENTRIES {
        let bytes = serialize_catalog(catalog);
        return Ok((append_chain(pf, &bytes)?, Vec::new()));
    }

    let mut hashes: std::collections::HashMap<u32, u64> =
        catalog.content_hashes.iter().copied().collect();
    let mut segments: Vec<CatalogSegment> = Vec::new();
    for (index, chunk) in entries.chunks(SEGMENT_ENTRIES).enumerate() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&as_u32(chunk.len(), "segment entry count").to_le_bytes());
        let mut chunk_hashes = Vec::new();
        for entry in chunk {
            encode_entry(&mut bytes, entry);
            if let Some(h) = hashes.remove(&entry.document_id) {
                chunk_hashes.push((entry.document_id, h));
            }
        }
        bytes.extend_from_slice(&as_u32(chunk_hashes.len(), "segment hash count").to_le_bytes());
        for (id, h) in &chunk_hashes {
            bytes.extend_from_slice(&id.to_le_bytes());
            bytes.extend_from_slice(&h.to_le_bytes());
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
    let mut orphans: Vec<(u32, u64)> = hashes.into_iter().collect();
    orphans.sort_unstable();

    let mut root = Vec::new();
    root.extend_from_slice(&SEGMENTED_MARKER.to_le_bytes());
    root.extend_from_slice(&as_u32(segments.len(), "catalog segment count").to_le_bytes());
    for seg in &segments {
        root.extend_from_slice(&seg.first_page.get().to_le_bytes());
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
pub(crate) fn catalog_fingerprint(pf: &mut PageFile, root: PageId) -> Result<u64, MqdbError> {
    use sha2::{Digest, Sha256};
    let first = pf.read_page(root)?;
    let count = u32::from_le_bytes(
        first[PAGE_HEADER_SIZE..PAGE_HEADER_SIZE + 4]
            .try_into()
            .expect("4 bytes"),
    );
    if count != SEGMENTED_MARKER {
        return Ok(crate::wal::digest(&first));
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
        let seg = read_chain(pf, PageId::new(decoder.read_u32()?))?;
        hasher.update((seg.len() as u64).to_le_bytes());
        hasher.update(&seg);
    }
    let d = hasher.finalize();
    Ok(u64::from_le_bytes(d[..8].try_into().expect("8 bytes")))
}

/// Reads the catalog chain rooted at `start_page`.
pub fn read_catalog_at(pf: &mut PageFile, start_page: PageId) -> Result<CatalogData, MqdbError> {
    if start_page.get() == 0 || start_page.get() >= pf.num_pages {
        return Err(invalid_data("catalog start page is missing"));
    }

    read_catalog_from(pf, start_page)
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
        if page_type != PAGE_TYPE_CATALOG {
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

/// Like [`read_catalog_at`], also returning the document segments the root
/// references so the writer can reuse them.
pub fn read_catalog_segments(
    pf: &mut PageFile,
    start_page: PageId,
) -> Result<(CatalogData, Vec<CatalogSegment>), MqdbError> {
    let bytes = read_chain(pf, start_page)?;
    let mut decoder = Decoder::new(&bytes);
    let entry_count = decoder.read_u32()?;
    let mut segments = Vec::new();
    let mut entries = Vec::new();
    let mut seg_hashes: Vec<(u32, u64)> = Vec::new();

    if entry_count == SEGMENTED_MARKER {
        let seg_count = usize::try_from(decoder.read_u32()?)
            .map_err(|_| invalid_data("catalog segment count exceeds usize range"))?;
        let mut pages = Vec::new();
        for _ in 0..seg_count {
            pages.push(PageId::new(decoder.read_u32()?));
        }
        for first_page in pages {
            let seg_bytes = read_chain(pf, first_page)?;
            let mut seg = Decoder::new(&seg_bytes);
            let count = seg.read_u32()?;
            for _ in 0..count {
                entries.push(decode_entry(&mut seg)?);
            }
            let hash_count = seg.read_u32()?;
            for _ in 0..hash_count {
                seg_hashes.push((seg.read_u32()?, seg.read_u64()?));
            }
            let used = seg.pos;
            segments.push(CatalogSegment {
                first_page,
                bytes: seg_bytes[..used].to_vec(),
            });
        }
    } else {
        let entry_count = usize::try_from(entry_count)
            .map_err(|_| invalid_data("catalog entry count exceeds usize range"))?;
        entries.reserve(entry_count.min(decoder.remaining()));
        for _ in 0..entry_count {
            entries.push(decode_entry(&mut decoder)?);
        }
    }

    let mut custom_tables = if decoder.remaining() >= 4 {
        let count = usize::try_from(decoder.read_u32()?)
            .map_err(|_| invalid_data("custom table count exceeds usize range"))?;
        let mut tables = Vec::with_capacity(count.min(decoder.remaining()));
        for _ in 0..count {
            let name = decoder.read_string_u16()?;
            let num_cols = usize::from(decoder.read_u16()?);
            let mut columns = Vec::with_capacity(num_cols);
            for _ in 0..num_cols {
                columns.push(decoder.read_string_u16()?);
            }
            let first_row_page = PageId::link(decoder.read_u32()?);
            let last_row_page = PageId::link(decoder.read_u32()?);
            let num_rows = decoder.read_u32()?;
            tables.push(CustomTableEntry {
                name,
                columns,
                first_row_page,
                last_row_page,
                num_rows,
                not_null: vec![],
                unique: vec![],
            });
        }
        tables
    } else {
        vec![]
    };

    let content_hashes = if decoder.remaining() >= 4 {
        let count = usize::try_from(decoder.read_u32()?)
            .map_err(|_| invalid_data("content hash count exceeds usize range"))?;
        let mut hashes = Vec::with_capacity(count.min(decoder.remaining()));
        for _ in 0..count {
            let document_id = decoder.read_u32()?;
            let hash = decoder.read_u64()?;
            hashes.push((document_id, hash));
        }
        hashes
    } else {
        vec![]
    };
    let content_hashes = if seg_hashes.is_empty() {
        content_hashes
    } else {
        seg_hashes.extend(content_hashes);
        seg_hashes
    };

    let views = if decoder.remaining() >= 4 {
        let count = usize::try_from(decoder.read_u32()?)
            .map_err(|_| invalid_data("view count exceeds usize range"))?;
        let mut views = Vec::with_capacity(count.min(decoder.remaining()));
        for _ in 0..count {
            let name = decoder.read_string_u16()?;
            let sql = decoder.read_string_u16()?;
            views.push(ViewEntry { name, sql });
        }
        views
    } else {
        vec![]
    };

    // Older blobs have no trailing byte here; they were always `Word`.
    let tokenizer = if decoder.remaining() >= 1 {
        TokenizerKind::from_u8(decoder.read_u8()?)?
    } else {
        TokenizerKind::Word
    };

    let mut vector_indexes = Vec::new();
    if decoder.remaining() >= 4 {
        let count = usize::try_from(decoder.read_u32()?)
            .map_err(|_| invalid_data("vector index count exceeds usize range"))?;
        for _ in 0..count {
            let name = decoder.read_string_u16()?;
            let table = decoder.read_string_u16()?;
            let column = decoder.read_string_u16()?;
            let first_page = PageId::new(decoder.read_u32()?);
            let table_rows = decoder.read_u32()?;
            vector_indexes.push(VectorIndexEntry {
                name,
                table,
                column,
                first_page,
                table_rows,
            });
        }
    }

    // Absent sections read as zero from the page padding.
    if decoder.remaining() >= 4 {
        let count = decoder.read_u32()?;
        for _ in 0..count {
            let name = decoder.read_string_u16()?;
            let table = custom_tables
                .iter_mut()
                .find(|t| t.name == name)
                .ok_or_else(|| invalid_data("constraints name an unknown table"))?;
            let width = table.columns.len();
            table.not_null = decode_columns(&mut decoder, width)?;
            let groups = decoder.read_u16()?;
            for _ in 0..groups {
                let group = decode_columns(&mut decoder, width)?;
                table.unique.push(group);
            }
        }
    }

    Ok((
        CatalogData {
            entries,
            custom_tables,
            content_hashes,
            views,
            tokenizer,
            vector_indexes,
        },
        segments,
    ))
}

#[cfg(test)]
mod tests {
    use std::{
        path::{Path, PathBuf},
        sync::atomic::{AtomicU64, Ordering},
    };

    use super::*;
    use crate::storage::page::{PAGE_TYPE_CATALOG, PageFile, make_page};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn test_file_path(name: &str) -> PathBuf {
        let unique = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("mq-db-catalog-tests");
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(format!("{name}-{unique}.mq-db"))
    }

    /// Encodes catalog bytes in the format that predates content-hash
    /// tracking (entries + custom tables, no trailing hash section); this
    /// mirrors what `.mq-db` files written by older `mq-db` versions look
    /// like on disk, to confirm `read_catalog` still parses them.
    fn serialize_catalog_pre_hash_format(entries: &[CatalogEntry]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&as_u32(entries.len(), "entry count").to_le_bytes());
        for entry in entries {
            out.extend_from_slice(&entry.document_id.to_le_bytes());
            match &entry.path {
                Some(path) => {
                    out.push(1);
                    out.extend_from_slice(&as_u16(path.len(), "path len").to_le_bytes());
                    out.extend_from_slice(path.as_bytes());
                }
                None => out.push(0),
            }
            out.extend_from_slice(&PageId::raw_link(entry.first_block_page).to_le_bytes());
            out.extend_from_slice(&entry.num_blocks.to_le_bytes());
            out.extend_from_slice(
                &as_u32(entry.zone_map_bytes.len(), "zone map len").to_le_bytes(),
            );
            out.extend_from_slice(&entry.zone_map_bytes);
            out.extend_from_slice(&PageId::raw_link(entry.index_start_page).to_le_bytes());
        }
        // Pre-migration files always had a (possibly empty) custom-table
        // count here, but no bytes at all after it.
        out.extend_from_slice(&as_u32(0, "table count").to_le_bytes());
        out
    }

    #[test]
    fn read_catalog_parses_pre_content_hash_format() {
        let path = test_file_path("pre-hash-format");
        let _ = std::fs::remove_file(&path);

        let entry = CatalogEntry {
            document_id: 7,
            path: Some("doc.md".to_string()),
            first_block_page: Some(PageId::new(3)),
            num_blocks: 5,
            zone_map_bytes: vec![1, 2, 3],
            index_start_page: Some(PageId::new(9)),
        };
        let bytes = serialize_catalog_pre_hash_format(std::slice::from_ref(&entry));

        let mut pf = PageFile::create(&path).unwrap();
        let page = make_page(PAGE_TYPE_CATALOG, PageId::new(1), None, &bytes);
        pf.append_page(&page).unwrap();
        pf.sync_header().unwrap();
        drop(pf);

        let mut reopened = PageFile::open(&path).unwrap();
        let CatalogData {
            entries,
            custom_tables,
            content_hashes,
            views,
            tokenizer,
            ..
        } = read_catalog(&mut reopened).unwrap();

        assert_eq!(entries, vec![entry]);
        assert!(custom_tables.is_empty());
        assert!(content_hashes.is_empty());
        assert!(views.is_empty());
        assert_eq!(tokenizer, TokenizerKind::Word);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn write_then_read_catalog_round_trips_content_hashes() {
        let path = test_file_path("hash-round-trip");
        let _ = std::fs::remove_file(&path);

        let entry = CatalogEntry {
            document_id: 1,
            path: Some("a.md".to_string()),
            first_block_page: Some(PageId::new(1)),
            num_blocks: 2,
            zone_map_bytes: vec![],
            index_start_page: None,
        };
        let hashes = vec![(1u32, 0xDEAD_BEEFu64), (2u32, 42u64)];

        let mut pf = PageFile::create(&path).unwrap();
        // Reserve page 1 the same way `Storage::create` does.
        let placeholder = make_page(PAGE_TYPE_CATALOG, PageId::new(1), None, &0u32.to_le_bytes());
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
        pf.sync_header().unwrap();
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
            document_id: 1,
            path: Some("a.md".to_string()),
            first_block_page: Some(PageId::new(1)),
            num_blocks: 2,
            zone_map_bytes: vec![],
            index_start_page: None,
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
        let placeholder = make_page(PAGE_TYPE_CATALOG, PageId::new(1), None, &0u32.to_le_bytes());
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
        pf.sync_header().unwrap();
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
                document_id: 1,
                path: Some("a.md".to_string()),
                first_block_page: Some(PageId::new(1)),
                num_blocks: 2,
                zone_map_bytes: vec![],
                index_start_page: None,
            };

            let mut pf = PageFile::create(&path).unwrap();
            let placeholder =
                make_page(PAGE_TYPE_CATALOG, PageId::new(1), None, &0u32.to_le_bytes());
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
            pf.sync_header().unwrap();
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

    fn entry(id: u32) -> CatalogEntry {
        CatalogEntry {
            document_id: id,
            path: Some(format!("doc-{id}.md")),
            first_block_page: Some(PageId::new(id + 10)),
            num_blocks: 3,
            zone_map_bytes: vec![7; 40],
            index_start_page: None,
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
        let hashes: Vec<_> = (0..1000u32).map(|i| (i, u64::from(i) * 3)).collect();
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
        let hashes = vec![(5u32, 1u64), (9999, 2)];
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
