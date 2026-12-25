use std::{
    collections::HashSet,
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    sync::{Mutex, RwLock},
};

use rustc_hash::FxHashMap;

/// In-memory state for a user-defined table.
///
/// `first_row_page` (the segment directory, `None` = not persisted), `last_row_page`
/// and `segments` track the on-disk rows, so commits rewrite only what changed.
/// `segments` that don't sum to `rows.len()` mean "rewrite everything".
#[derive(Clone)]
pub(crate) struct CustomTableState {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<crate::storage::codec::Cell>>,
    pub first_row_page: Option<PageId>,
    pub last_row_page: Option<PageId>,
    pub segments: Vec<crate::storage::RowSegment>,
    pub not_null: Vec<usize>,
    pub unique: Vec<Vec<usize>>,
    pub types: Vec<crate::storage::catalog::ColumnType>,
}

pub(crate) struct TxSnapshot {
    pub documents: Vec<Document>,
    pub custom_tables: FxHashMap<String, CustomTableState>,
    pub views: FxHashMap<String, String>,
    pub vector_indexes: FxHashMap<String, VectorIndexState>,
    pub content_hashes: FxHashMap<DocumentId, u64>,
    /// Session that ran `BEGIN`.
    pub owner: u64,
    /// Another session mutated the catalog, so rollback must refuse.
    pub external_write: bool,
    /// The owner changed something whose catalog flush waits for `COMMIT`.
    pub flush_pending: bool,
}

use mq_markdown::Markdown;

mod ingest;
mod merge;
pub use ingest::DocumentChange;
pub use merge::{MergeReport, RevertReport};
pub(crate) mod lazy;
mod persist;
mod transaction;
mod vector_indexes;
pub(crate) use vector_indexes::VectorIndexState;

/// Alias of a store mounted via `ATTACH` or `--attach`: lowercased, and never
/// a reserved name. Only constructible through [`DatabaseAlias::parse`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DatabaseAlias(String);

impl DatabaseAlias {
    const RESERVED: [&'static str; 4] = ["main", "blocks", "documents", "links"];

    /// Validates and normalizes a raw alias string.
    pub fn parse(raw: &str) -> Result<Self, MqdbError> {
        if raw.is_empty() {
            return Err(MqdbError::SqlExec("database alias cannot be empty".into()));
        }

        let lower = raw.to_ascii_lowercase();

        if Self::RESERVED.contains(&lower.as_str()) {
            return Err(MqdbError::SqlExec(format!(
                "'{raw}' is a reserved name and cannot be used as a database alias"
            )));
        }

        Ok(Self(lower))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for DatabaseAlias {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::borrow::Borrow<str> for DatabaseAlias {
    fn borrow(&self) -> &str {
        &self.0
    }
}

use crate::{
    block::{BlockType, DocumentId},
    document::Document,
    error::MqdbError,
    index,
    indexes::{DocumentIndex, TokenizerKind},
    storage::{
        Storage,
        catalog::{CatalogData, CatalogEntry, CatalogRef, CustomTableEntry, ViewEntry},
        codec::{decode_zone_map, encode_zone_map},
        page::{FILE_VERSION, PAGE_SIZE, PageId},
    },
};

/// Writes rows of tables not yet persisted, then builds all catalog entries.
fn persist_unsaved_table_rows(
    storage: &mut Storage,
    custom_tables: &RwLock<FxHashMap<String, CustomTableState>>,
) -> Result<Vec<CustomTableEntry>, MqdbError> {
    let mut guard = custom_tables.write().unwrap();

    for state in guard.values_mut() {
        if state.first_row_page.is_none() && !state.rows.is_empty() {
            let (first, segments) = storage.write_table_segments(&state.rows, &state.segments)?;
            state.first_row_page = first;
            state.last_row_page = first;
            state.segments = segments;
        }
    }

    Ok(guard
        .iter()
        .map(|(name, state)| CustomTableEntry {
            name: name.clone(),
            columns: state.columns.clone(),
            first_row_page: state.first_row_page,
            last_row_page: state.last_row_page,
            num_rows: state.rows.len() as u32,
            not_null: state.not_null.clone(),
            unique: state.unique.clone(),
            types: state.types.clone(),
        })
        .collect())
}

/// Summary of a [`DocumentStore::reindex_paths`] run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReindexReport {
    pub added: Vec<PathBuf>,
    /// Paths re-parsed because their content changed.
    pub updated: Vec<PathBuf>,
    /// Paths skipped because their content hash matched.
    pub unchanged: usize,
    /// Paths pruned from the store.
    pub removed: Vec<PathBuf>,
    /// Unreadable or unparsable paths, with errors.
    pub failed: Vec<(PathBuf, String)>,
}

/// Aggregate statistics over a store's documents/blocks (see
/// [`DocumentStore::stats`]).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StoreStats {
    pub documents: usize,
    pub blocks: usize,
    /// `(block_type, count)`, most frequent first.
    pub block_type_counts: Vec<(BlockType, usize)>,
    /// `(language, count)`, most frequent first, code blocks only.
    pub code_lang_counts: Vec<(String, usize)>,
}

/// Result of [`DocumentStore::vacuum`]: page counts before/after compaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VacuumReport {
    pub pages_before: u32,
    pub pages_after: u32,
}

impl VacuumReport {
    pub fn bytes_reclaimed(&self) -> u64 {
        u64::from(self.pages_before.saturating_sub(self.pages_after)) * PAGE_SIZE as u64
    }
}

/// When [`DocumentStore::auto_vacuum`] compacts the file: after a write, once it
/// has `min_pages` and grew by `growth_percent` since last compact. Off by
/// default, and never while a write-ahead log is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoVacuum {
    pub enabled: bool,
    pub min_pages: u32,
    pub growth_percent: u32,
    /// File size (pages) when last known compact; 0 until first set.
    baseline_pages: u32,
}

impl Default for AutoVacuum {
    fn default() -> Self {
        Self {
            enabled: false,
            // 8 MiB
            min_pages: 1024,
            growth_percent: 100,
            baseline_pages: 0,
        }
    }
}

impl AutoVacuum {
    pub fn new(min_pages: u32, growth_percent: u32) -> Self {
        Self {
            enabled: true,
            min_pages,
            growth_percent,
            baseline_pages: 0,
        }
    }

    pub fn disabled() -> Self {
        Self::default()
    }

    /// Enabled with the default thresholds.
    pub fn enabled() -> Self {
        Self {
            enabled: true,
            ..Self::default()
        }
    }

    fn due(&self, pages: u32) -> bool {
        let grown = u64::from(self.baseline_pages) * u64::from(100 + self.growth_percent) / 100;
        self.enabled && pages >= self.min_pages && u64::from(pages) >= grown
    }
}

/// The top-level embedded document store.
///
/// - [`DocumentStore::new`] / [`DocumentStore::add_str`]: in memory
/// - [`DocumentStore::load`]: reads all blocks from a `.mq-db` file
/// - [`DocumentStore::open`]: reads the catalog only; see
///   [`load_all_blocks`](DocumentStore::load_all_blocks)
///
/// Call [`load_all_indexes`](DocumentStore::load_all_indexes) to cache
/// secondary indexes across [`crate::SqlEngine`] constructions.
///
/// # Example
///
/// ```rust
/// use mq_db::DocumentStore;
///
/// let mut store = DocumentStore::new();
/// store.add_str("# Hello\n\nWorld").unwrap();
///
/// assert_eq!(store.len(), 1);
/// ```
pub struct DocumentStore {
    documents: Vec<Document>,
    next_doc_id: DocumentId,
    /// When `false`, source line/column spans are discarded after parsing.
    store_spans: bool,
    /// Full-text tokenizer strategy, fixed at creation (see `set_tokenizer`).
    tokenizer: TokenizerKind,
    /// Storage file kept for lazy loading; `None` for in-memory or `load()`ed stores.
    pub(crate) storage: Mutex<Option<Storage>>,
    pub(crate) source: Option<PathBuf>,
    /// Index cache, parallel to `documents`; `None` = not built yet.
    pub(crate) doc_indexes: Vec<Option<DocumentIndex>>,
    /// Set by [`DocumentStore::open_lazy`]: documents with no blocks in
    /// memory are read from here on demand.
    pub(crate) lazy: Option<lazy::LazySource>,
    /// User tables by name. `RwLock` so DDL works with `&DocumentStore`.
    pub(crate) custom_tables: RwLock<FxHashMap<String, CustomTableState>>,
    /// Views: name → `SELECT` text, run on every reference.
    pub(crate) views: RwLock<FxHashMap<String, String>>,
    /// Vector (HNSW) indexes over custom-table columns, keyed by index name.
    pub(crate) vector_indexes: RwLock<FxHashMap<String, VectorIndexState>>,
    /// `ATTACH`ed stores; never persisted.
    pub(crate) attached: RwLock<FxHashMap<DatabaseAlias, DocumentStore>>,
    /// Source content hashes for [`reindex_paths`](DocumentStore::reindex_paths);
    /// a missing entry means "always reindex".
    pub(crate) content_hashes: FxHashMap<DocumentId, u64>,
    pub(crate) tx_snapshot: Mutex<Option<TxSnapshot>>,
    /// Serializes DDL/DML with flush or rollback, so a failed flush can't undo
    /// another thread's commit.
    pub(crate) catalog_commit: Mutex<()>,
    /// Fixed session for [`execute_sql_mut`](DocumentStore::execute_sql_mut).
    pub(crate) write_session: u64,
    /// Directories SQL may write files under; `None` = anywhere.
    pub(crate) write_roots: Option<Vec<PathBuf>>,
    pub(crate) auto_vacuum: AutoVacuum,
}

static NEXT_SESSION_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl Default for DocumentStore {
    fn default() -> Self {
        Self {
            documents: Vec::new(),
            next_doc_id: DocumentId::new(0),
            store_spans: true,
            tokenizer: TokenizerKind::Word,
            storage: Mutex::new(None),
            source: None,
            doc_indexes: Vec::new(),
            lazy: None,
            custom_tables: RwLock::new(FxHashMap::default()),
            views: RwLock::new(FxHashMap::default()),
            vector_indexes: RwLock::new(FxHashMap::default()),
            attached: RwLock::new(FxHashMap::default()),
            content_hashes: FxHashMap::default(),
            tx_snapshot: Mutex::new(None),
            catalog_commit: Mutex::new(()),
            write_session: DocumentStore::new_session_id(),
            write_roots: None,
            auto_vacuum: AutoVacuum::default(),
        }
    }
}

/// The directory holding `path`; `.` for a bare file name.
fn containing_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

// Bump when `index::build_blocks` produces different blocks for the same
// Markdown, so `reindex_paths` re-parses everything.
// 2: one block per paragraph, link text instead of URLs in `content`.
const BLOCK_MODEL_VERSION: u32 = 2;

fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    BLOCK_MODEL_VERSION.hash(&mut hasher);
    bytes.hash(&mut hasher);
    hasher.finish()
}

fn diff_written_paths(before: &[Document], after: &[Document]) -> Vec<String> {
    after
        .iter()
        .filter_map(|a| {
            let b = before.iter().find(|d| d.id == a.id)?;

            if b.blocks != a.blocks {
                a.path.as_ref().map(|p| p.to_string_lossy().to_string())
            } else {
                None
            }
        })
        .collect()
}

/// Reads `files` in order on a small thread pool.
pub(crate) fn read_files_parallel(files: &[PathBuf]) -> Vec<Result<String, MqdbError>> {
    let worker_count = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(files.len().max(1));
    if worker_count <= 1 {
        return files
            .iter()
            .map(|p| std::fs::read_to_string(p).map_err(MqdbError::from))
            .collect();
    }

    let chunk_size = files.len().div_ceil(worker_count);
    std::thread::scope(|scope| {
        files
            .chunks(chunk_size)
            .map(|chunk| {
                scope.spawn(move || {
                    chunk
                        .iter()
                        .map(|p| std::fs::read_to_string(p).map_err(MqdbError::from))
                        .collect::<Vec<_>>()
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .flat_map(|handle| handle.join().expect("file-read worker thread panicked"))
            .collect()
    })
}

impl DocumentStore {
    /// The file this store was opened or loaded from, if any.
    pub fn backing_path(&self) -> Option<&Path> {
        self.source.as_deref()
    }

    /// A fresh transaction-owner ID for
    /// [`SqlEngine::with_session`](crate::sql::SqlEngine::with_session).
    pub fn new_session_id() -> u64 {
        NEXT_SESSION_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    pub fn new() -> Self {
        Self::default()
    }

    /// When `false`, later added blocks drop source spans (~21 bytes per block).
    pub fn set_store_spans(&mut self, val: bool) {
        self.store_spans = val;
    }

    /// The full-text tokenizer.
    pub fn tokenizer(&self) -> TokenizerKind {
        self.tokenizer
    }

    /// Sets the tokenizer. Errors once documents exist, as cached indexes depend on it.
    pub fn set_tokenizer(&mut self, kind: TokenizerKind) -> Result<(), MqdbError> {
        if !self.documents.is_empty() {
            return Err(MqdbError::Storage(
                "cannot change tokenizer on a store that already has documents".into(),
            ));
        }

        self.tokenizer = kind;
        Ok(())
    }

    /// Registers or replaces a custom table. Values are all strings.
    pub fn register_table(
        &mut self,
        name: impl Into<String>,
        columns: Vec<String>,
        rows: Vec<Vec<String>>,
    ) {
        let name = name.into();
        self.drop_vector_indexes_for_table(&name);
        self.custom_tables.write().unwrap().insert(
            name,
            CustomTableState {
                columns,
                rows: rows
                    .into_iter()
                    .map(|r| r.into_iter().map(Some).collect())
                    .collect(),
                first_row_page: None,
                last_row_page: None,
                segments: vec![],
                not_null: vec![],
                unique: vec![],
                types: vec![],
            },
        );
    }

    /// Remove a previously registered custom table. Returns `true` if it existed.
    pub fn unregister_table(&mut self, name: &str) -> bool {
        self.drop_vector_indexes_for_table(name);
        self.custom_tables.write().unwrap().remove(name).is_some()
    }

    /// Attach another `.mq-db` store under `alias`, queryable as
    /// `<alias>.<table>`. Session-scoped; not persisted.
    pub fn attach(&self, alias: DatabaseAlias, path: &Path) -> Result<(), MqdbError> {
        if self.attached.read().unwrap().contains_key(&alias) {
            return Err(MqdbError::SqlExec(format!(
                "database alias '{alias}' is already attached — DETACH it first"
            )));
        }

        let mut other = DocumentStore::load(path)?;
        other.load_all_indexes()?;
        self.attached.write().unwrap().insert(alias, other);
        Ok(())
    }

    /// Detach a previously `attach`ed store. Returns `true` if `alias` was
    /// attached, `false` otherwise.
    pub fn detach(&self, alias: &str) -> bool {
        self.attached
            .write()
            .unwrap()
            .remove(alias.to_ascii_lowercase().as_str())
            .is_some()
    }

    /// All documents.
    pub fn documents(&self) -> &[Document] {
        &self.documents
    }

    /// Looks up a document by ID.
    pub fn get_document(&self, id: DocumentId) -> Option<&Document> {
        self.documents.iter().find(|d| d.id == id)
    }

    /// Number of documents.
    pub fn len(&self) -> usize {
        self.documents.len()
    }

    /// Whether there are no documents.
    pub fn is_empty(&self) -> bool {
        self.documents.is_empty()
    }

    /// Block-type and code-language statistics. Lazy stores count no blocks until
    /// [`make_resident`](Self::make_resident).
    pub fn stats(&self) -> StoreStats {
        let mut type_counts: FxHashMap<BlockType, usize> = FxHashMap::default();
        let mut lang_counts: FxHashMap<String, usize> = FxHashMap::default();
        let mut total_blocks = 0usize;

        for doc in &self.documents {
            total_blocks += doc.blocks.len();

            for block in &doc.blocks {
                *type_counts.entry(block.block_type.clone()).or_insert(0) += 1;
                if block.block_type == BlockType::Code
                    && let Some(lang) = block.code_lang()
                {
                    *lang_counts.entry(lang.to_string()).or_insert(0) += 1;
                }
            }
        }

        let mut block_type_counts: Vec<(BlockType, usize)> = type_counts.into_iter().collect();
        block_type_counts.sort_by_key(|(_, v)| std::cmp::Reverse(*v));
        let mut code_lang_counts: Vec<(String, usize)> = lang_counts.into_iter().collect();
        code_lang_counts.sort_by_key(|(_, v)| std::cmp::Reverse(*v));

        StoreStats {
            documents: self.documents.len(),
            blocks: total_blocks,
            block_type_counts,
            code_lang_counts,
        }
    }

    // Lazy loading

    /// Load blocks for every document that has not yet been loaded.
    ///
    /// No-op when the store was built in memory or fully loaded via `load()`.
    pub fn load_all_blocks(&mut self) -> Result<(), MqdbError> {
        let mut guard = self.storage.lock().unwrap();
        let storage = match guard.as_mut() {
            Some(s) => s,
            None => return Ok(()),
        };
        for doc in &mut self.documents {
            if doc.blocks.is_empty() && doc.block_count > 0 {
                doc.blocks = storage.read_blocks(doc.first_block_page, doc.block_count)?;
            }
        }

        Ok(())
    }

    /// Builds or loads and caches every document's index. Call after
    /// [`load_all_blocks`](DocumentStore::load_all_blocks).
    pub fn load_all_indexes(&mut self) -> Result<(), MqdbError> {
        for i in 0..self.documents.len() {
            if self.doc_indexes[i].is_some() {
                continue;
            }

            let idx = self.build_or_load_index_at(i)?;
            self.doc_indexes[i] = Some(idx);
        }

        Ok(())
    }

    fn build_or_load_index_at(&mut self, i: usize) -> Result<DocumentIndex, MqdbError> {
        let index_start_page = self.documents[i].index_start_page;

        if let Some(index_start_page) = index_start_page {
            let mut guard = self.storage.lock().unwrap();
            if let Some(storage) = guard.as_mut()
                && storage.file_version().is_current()
            {
                let bytes = storage.read_index_bytes(index_start_page)?;
                return DocumentIndex::from_bytes(&bytes);
            }
        }

        Ok(DocumentIndex::build(
            &self.documents[i].blocks,
            self.tokenizer,
        ))
    }

    pub(crate) fn get_doc_index(&self, i: usize) -> Option<&DocumentIndex> {
        self.doc_indexes.get(i).and_then(|o| o.as_ref())
    }

    fn catalog_entries(&self) -> Vec<CatalogEntry> {
        self.documents
            .iter()
            .map(|d| CatalogEntry {
                document_id: d.id,
                path: d.path.as_ref().map(|p| p.to_string_lossy().into_owned()),
                first_block_page: d.first_block_page,
                num_blocks: d.block_count,
                zone_map_bytes: encode_zone_map(&d.zone_maps),
                index_start_page: d.index_start_page,
            })
            .collect()
    }

    /// `(path, bytes)` of documents whose file still holds the indexed bytes, so a
    /// stored path can't be used to read a file the store did not index.
    pub fn verified_file_contents(&self) -> Vec<(PathBuf, String)> {
        self.documents
            .iter()
            .filter_map(|d| {
                let path = d.path.as_deref()?;
                let want = self.content_hashes.get(&d.id)?;
                let bytes = std::fs::read(path).ok()?;
                (hash_bytes(&bytes) == *want).then_some(())?;
                Some((path.to_path_buf(), String::from_utf8(bytes).ok()?))
            })
            .collect()
    }

    fn content_hash_pairs(&self) -> Vec<(DocumentId, u64)> {
        self.content_hashes.iter().map(|(k, v)| (*k, *v)).collect()
    }

    fn views_entries(&self) -> Vec<ViewEntry> {
        self.views
            .read()
            .unwrap()
            .iter()
            .map(|(name, sql)| ViewEntry {
                name: name.clone(),
                sql: sql.clone(),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests;
