use crate::storage::record::BlobRef;
use std::{
    collections::HashSet,
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, RwLock, Weak, atomic::AtomicBool},
};

use rustc_hash::FxHashMap;

/// In-memory state for a user-defined table.
///
/// `first_row_page` (the segment directory, `None` = not persisted), `last_row_page`
/// and `segments` track the on-disk rows, so commits rewrite only what changed.
/// `segments` that don't sum to `rows.len()` mean "rewrite everything".
#[derive(Clone)]
#[cfg_attr(test, derive(Default))]
pub(crate) struct CustomTableState {
    pub columns: Vec<String>,
    pub rows: Rows,
    pub first_row_page: Option<PageId>,
    pub last_row_page: Option<PageId>,
    pub segments: Vec<crate::storage::RowSegment>,
    pub not_null: Vec<usize>,
    pub unique: Vec<Vec<usize>>,
    pub types: Vec<crate::storage::catalog::ColumnType>,
    /// `DEFAULT` expressions as SQL text, with the position of their column.
    pub defaults: Vec<(usize, String)>,
    pub indexes: Vec<crate::storage::catalog::TableIndex>,
}

use mq_markdown::Markdown;

mod catalog;
mod catalog_lock;
mod ingest;
mod merge;
pub use ingest::DocumentChange;
pub use merge::{MergeReport, RevertReport};
pub(crate) mod lazy;
mod persist;
mod transaction;
pub(crate) use catalog::Catalog;
pub(crate) use catalog_lock::{CatalogGuard, CatalogLock};
use transaction::{ReadTransaction, Transaction};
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
    parallel,
    storage::{
        Storage,
        catalog::{CatalogData, CatalogEntry, CatalogRef, CustomTableEntry, ViewEntry},
        codec::{decode_zone_map, encode_zone_map},
        page::{FILE_VERSION, PAGE_SIZE, PageId},
        rows::Rows,
    },
};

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
    /// Shared with copies of this store until changed.
    documents: Vec<Arc<Document>>,
    next_doc_id: DocumentId,
    /// When `false`, source line/column spans are discarded after parsing.
    store_spans: bool,
    /// Full-text tokenizer strategy, fixed at creation (see `set_tokenizer`).
    tokenizer: TokenizerKind,
    /// Storage file kept for lazy loading; `None` for in-memory or `load()`ed stores.
    pub(crate) storage: Arc<Mutex<Option<Storage>>>,
    /// The flag of `storage`, readable while a write holds that lock.
    pub(crate) must_reopen: Arc<AtomicBool>,
    pub(crate) source: Option<PathBuf>,
    /// Index cache, parallel to `documents`; `None` = not built yet.
    pub(crate) doc_indexes: Vec<Option<Arc<DocumentIndex>>>,
    /// Set by [`DocumentStore::open_lazy`]: documents with no blocks in
    /// memory are read from here on demand.
    pub(crate) lazy: Option<Arc<lazy::LazySource>>,
    /// The last committed tables, views and vector indexes. Locked only to swap or
    /// clone the `Arc`, so DDL works with `&DocumentStore`.
    pub(crate) catalog: RwLock<Arc<Catalog>>,
    /// `ATTACH`ed stores; never persisted.
    pub(crate) attached: Arc<RwLock<FxHashMap<DatabaseAlias, DocumentStore>>>,
    /// Source content hashes for [`reindex_paths`](DocumentStore::reindex_paths);
    /// a missing entry means "always reindex".
    pub(crate) content_hashes: FxHashMap<DocumentId, u64>,
    pub(crate) transaction: Mutex<Option<Transaction>>,
    /// By session.
    read_transactions: Mutex<FxHashMap<u64, ReadTransaction>>,
    /// Signalled when `transaction` ends.
    transaction_ended: Condvar,
    busy_timeout: std::time::Duration,
    /// Held by a change from reading the version it starts from until its own is
    /// stored, so none is lost.
    pub(crate) catalog_commit: CatalogLock,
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
            must_reopen: Default::default(),
            storage: Arc::default(),
            source: None,
            doc_indexes: Vec::new(),
            lazy: None,
            catalog: RwLock::default(),
            attached: Arc::default(),
            content_hashes: FxHashMap::default(),
            transaction: Mutex::new(None),
            read_transactions: Mutex::default(),
            transaction_ended: Condvar::new(),
            busy_timeout: Default::default(),
            catalog_commit: CatalogLock::default(),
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

fn diff_written_paths(before: &[Arc<Document>], after: &[Arc<Document>]) -> Vec<String> {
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

/// Reads `files` in order, on threads.
pub(crate) fn read_files_parallel(files: &[PathBuf]) -> Vec<Result<String, MqdbError>> {
    parallel::map(files, 1, |p| {
        std::fs::read_to_string(p).map_err(MqdbError::from)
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

    /// Registers or replaces a custom table. Values are all strings. Part of the
    /// transaction [`execute_sql_mut`](Self::execute_sql_mut) has open, if any;
    /// [`MqdbError::Busy`] during another session's.
    pub fn register_table(
        &mut self,
        name: impl Into<String>,
        columns: Vec<String>,
        rows: Vec<Vec<String>>,
    ) -> Result<(), MqdbError> {
        let name = name.into();
        let state = Arc::new(CustomTableState {
            columns,
            rows: rows
                .into_iter()
                .map(|r| r.into_iter().map(Some).collect::<Vec<_>>())
                .collect(),
            first_row_page: None,
            last_row_page: None,
            segments: vec![],
            not_null: vec![],
            unique: vec![],
            types: vec![],
            defaults: vec![],
            indexes: vec![],
        });
        self.edit_as_writer(|c| {
            c.drop_vector_indexes_of(&name);
            c.tables.insert(name, state);
        })
    }

    /// Removes a custom table. Returns `true` if it existed. Transactions are
    /// treated as by [`register_table`](Self::register_table).
    pub fn unregister_table(&mut self, name: &str) -> Result<bool, MqdbError> {
        let mut existed = false;
        self.edit_as_writer(|c| {
            c.drop_vector_indexes_of(name);
            existed = c.tables.remove(name).is_some();
        })?;
        Ok(existed)
    }

    /// A copy to change while this store goes on being read. It shares the documents
    /// and the open file, so once it is changed this store must only be read, and
    /// neither may be vacuumed or reopened until the other is dropped. An open
    /// transaction is not copied.
    #[doc(hidden)]
    pub fn next_version(&self) -> Self {
        Self {
            documents: self.documents.clone(),
            next_doc_id: self.next_doc_id,
            store_spans: self.store_spans,
            tokenizer: self.tokenizer,
            storage: Arc::clone(&self.storage),
            must_reopen: Arc::clone(&self.must_reopen),
            source: self.source.clone(),
            doc_indexes: self.doc_indexes.clone(),
            lazy: self.lazy.clone(),
            catalog: RwLock::new(self.committed()),
            attached: Arc::clone(&self.attached),
            content_hashes: self.content_hashes.clone(),
            transaction: Mutex::new(None),
            read_transactions: Mutex::default(),
            transaction_ended: Condvar::new(),
            busy_timeout: self.busy_timeout,
            catalog_commit: CatalogLock::default(),
            write_session: self.write_session,
            write_roots: self.write_roots.clone(),
            auto_vacuum: self.auto_vacuum,
        }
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
    pub fn documents(&self) -> &[Arc<Document>] {
        &self.documents
    }

    /// Looks up a document by ID.
    pub fn get_document(&self, id: DocumentId) -> Option<&Document> {
        self.documents.iter().find(|d| d.id == id).map(Arc::as_ref)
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
        match self.storage.lock().unwrap().as_mut() {
            Some(storage) => persist::load_missing_blocks(storage, &mut self.documents),
            None => Ok(()),
        }
    }

    /// Builds or loads and caches every document's index. Call after
    /// [`load_all_blocks`](DocumentStore::load_all_blocks).
    pub fn load_all_indexes(&mut self) -> Result<(), MqdbError> {
        if let Some(storage) = self.storage.lock().unwrap().as_mut()
            && storage.file_version().has_current_index()
        {
            let (positions, pages): (Vec<usize>, Vec<BlobRef>) = self
                .documents
                .iter()
                .enumerate()
                .filter(|&(i, _)| self.doc_indexes[i].is_none())
                .filter_map(|(i, doc)| Some((i, doc.index_at?)))
                .unzip();

            for (i, index) in positions
                .into_iter()
                .zip(persist::load_indexes(storage, &pages)?)
            {
                self.doc_indexes[i] = Some(Arc::new(index));
            }
        }

        let missing: Vec<usize> = (0..self.documents.len())
            .filter(|&i| self.doc_indexes[i].is_none())
            .collect();
        let built = parallel::map(&missing, persist::MIN_DOCS_PER_THREAD, |&i| {
            DocumentIndex::build(&self.documents[i].blocks, self.tokenizer)
        });

        for (i, index) in missing.into_iter().zip(built) {
            self.doc_indexes[i] = Some(Arc::new(index));
        }

        Ok(())
    }

    pub(crate) fn get_doc_index(&self, i: usize) -> Option<&DocumentIndex> {
        self.doc_indexes.get(i)?.as_deref()
    }

    fn catalog_entries(&self) -> Vec<CatalogEntry> {
        self.documents
            .iter()
            .filter(|d| d.blocks_at.is_some() || d.block_count == 0)
            .map(|d| CatalogEntry {
                document_id: d.id,
                path: d.path.as_ref().map(|p| p.to_string_lossy().into_owned()),
                blocks_at: d.blocks_at,
                num_blocks: d.block_count,
                zone_map_bytes: encode_zone_map(&d.zone_maps),
                index_at: d.index_at,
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
}

#[cfg(test)]
mod tests;
