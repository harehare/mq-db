use super::vector_indexes::states_from_entries;
use super::*;
use crate::{
    fsio, parallel, storage, storage::codec::decode_blocks, storage::page::FormatVersion,
    storage::record::BlobRef, wal,
};
use std::time::Instant;

/// A fully written replacement file, already renamed into place.
struct Replacement {
    storage: Storage,
    documents: FxHashMap<DocumentId, (Option<BlobRef>, Option<BlobRef>)>,
    tables: Vec<(String, Option<PageId>, Vec<crate::storage::RowSegment>)>,
    vectors: Vec<(String, PageId)>,
    /// The directory sync after the rename failed.
    sync_error: Option<MqdbError>,
}

use super::{Access, ReadOnlyStore};

impl DocumentStore {
    /// Atomically persists all documents and indexes to `path` via `path.tmp`.
    /// Errors for the store's own backing file; use [`vacuum`](Self::vacuum).
    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), MqdbError> {
        let path = path.as_ref();

        if let Some(storage) = self.storage.lock().unwrap().as_ref()
            && storage.same_backing_file(path)?
        {
            return Err(MqdbError::Storage(
                "save cannot target the store's own open backing file — use vacuum instead".into(),
            ));
        }

        self.save_inner(path, false).map(|_| ())
    }

    /// [`Self::save`] in format v9, for tests of reading and migrating it.
    #[doc(hidden)]
    pub fn save_as_v9(&self, path: impl AsRef<Path>) -> Result<(), MqdbError> {
        let replacement = self.build_and_publish(path.as_ref(), false, FormatVersion::V9)?;
        replacement.sync_error.map_or(Ok(()), Err)
    }

    /// `write_lock_held` is for migration, which holds one lock throughout.
    /// Returns the new file's storage, still holding its inode lock.
    fn save_inner(&self, path: &Path, write_lock_held: bool) -> Result<Storage, MqdbError> {
        let replacement = self.build_and_publish(path, write_lock_held, FormatVersion::CURRENT)?;

        match replacement.sync_error {
            Some(err) => Err(err),
            None => Ok(replacement.storage),
        }
    }

    /// Builds and renames over `path`. A failed directory sync is returned inside
    /// the result, since the path already names the replacement.
    fn build_and_publish(
        &self,
        path: &Path,
        write_lock_held: bool,
        version: FormatVersion,
    ) -> Result<Replacement, MqdbError> {
        let docs = self.committed_documents();

        // `add_str` accepts documents too large to encode.
        for doc in &docs.documents {
            super::ingest::check_document_encodable(doc).map_err(|e| match &doc.path {
                Some(p) => MqdbError::Storage(format!("{}: {e}", p.display())),
                None => e,
            })?;
        }

        // Lock the sidecar for build and publish, unless this store already holds it.
        let save_lock = {
            let guard = self.storage.lock().unwrap();
            let already_locked = write_lock_held
                || match guard.as_ref() {
                    Some(storage) => storage.same_backing_file(path)?,
                    None => false,
                };

            if already_locked {
                None
            } else {
                Some(Storage::acquire_write_lock(path)?)
            }
        };
        // Held to the end, so no branch is cut from the file being replaced.
        let _registry = crate::storage::BranchRegistryLock::acquire(path)?;
        Storage::refuse_if_branched(path)?;
        let tmp_path = PathBuf::from(format!("{}.tmp", path.to_string_lossy()));

        if tmp_path.exists() {
            fsio::remove_file(&tmp_path)?;
        }

        let write_result = (|| -> Result<Replacement, MqdbError> {
            fsio::create_like(&tmp_path, path)?;

            let mut storage = Storage::create(&tmp_path)?;

            if version == FormatVersion::V9 {
                storage.write_as_v9()?;
            }
            let mut entries = Vec::with_capacity(docs.documents.len());

            // Phase 1: write block data
            let mut unloaded = FxHashMap::default();

            for (i, doc) in docs.documents.iter().enumerate() {
                // Writing a lazy document's empty block list would erase it.
                let doc = if doc.blocks.is_empty() && doc.block_count > 0 {
                    let mut full = Document::clone(doc);
                    let mut guard = self.storage.lock().unwrap();
                    let source = guard.as_mut().ok_or_else(|| {
                        MqdbError::Storage(format!("document {} is not loaded", doc.id))
                    })?;
                    full.blocks = source.read_blocks(doc.blocks_at, doc.block_count)?;
                    std::borrow::Cow::Owned(full)
                } else {
                    std::borrow::Cow::Borrowed(doc.as_ref())
                };
                let blocks_at = storage.write_document(&doc)?;

                entries.push(CatalogEntry {
                    document_id: doc.id,
                    path: doc.path.as_ref().map(|p| p.to_string_lossy().into_owned()),
                    blocks_at: Some(blocks_at),
                    num_blocks: doc.block_count,
                    zone_map_bytes: encode_zone_map(&doc.zone_maps),
                    index_at: None,
                });

                if let std::borrow::Cow::Owned(full) = doc {
                    unloaded.insert(i, full.blocks);
                }
            }

            // Phase 2: write secondary indexes
            for (i, doc) in docs.documents.iter().enumerate() {
                let idx = if let Some(cached) = docs.indexes.get(i).and_then(|o| o.as_deref()) {
                    std::borrow::Cow::Borrowed(cached)
                } else {
                    let blocks = unloaded.get(&i).unwrap_or(&doc.blocks);
                    std::borrow::Cow::Owned(DocumentIndex::build(blocks, self.tokenizer))
                };

                let bytes = idx.to_bytes();

                entries[i].index_at = Some(storage.write_document_index(&bytes)?);
            }

            // Rows are written fresh: `first_row_page` points into the old file.
            let catalog = self.committed();
            let mut custom = Vec::with_capacity(catalog.tables.len());
            let mut tables = Vec::with_capacity(catalog.tables.len());

            for (name, state) in &catalog.tables {
                let (first_row_page, segments) = storage.write_table_segments(&state.rows, &[])?;
                let last_row_page = first_row_page;

                tables.push((name.clone(), first_row_page, segments));
                custom.push(CustomTableEntry {
                    name: name.clone(),
                    columns: state.columns.clone(),
                    first_row_page,
                    last_row_page,
                    num_rows: state.rows.len() as u32,
                    not_null: state.not_null.clone(),
                    unique: state.unique.clone(),
                    types: state.types.clone(),
                    defaults: state.defaults.clone(),
                    indexes: state.indexes.clone(),
                });
            }

            // Likewise for vector indexes.
            let mut vector_entries = Vec::new();
            let mut vectors = Vec::new();

            for (name, state) in catalog.current_vector_indexes() {
                let index = self.load_vector_index(name, state)?;
                let first_page = storage.write_index(&index.to_bytes())?;

                vectors.push((name.clone(), first_page));
                vector_entries.push(crate::storage::catalog::VectorIndexEntry {
                    name: name.clone(),
                    table: state.table.clone(),
                    column: state.column.clone(),
                    first_page,
                    table_rows: state.indexed_rows,
                });
            }

            vector_entries.sort_by(|a, b| a.name.cmp(&b.name));

            storage.flush_catalog(&CatalogRef {
                entries: &entries,
                custom_tables: &custom,
                content_hashes: &content_hash_pairs(&docs),
                views: &self.committed_view_entries(),
                tokenizer: self.tokenizer,
                vector_indexes: &vector_entries,
                next_document_id: self.next_doc_id,
            })?;
            // Validate the new file before the rename publishes it.
            let CatalogData {
                entries: written, ..
            } = storage.load_catalog()?;
            let documents = written
                .into_iter()
                .map(|e| (e.document_id, (e.blocks_at, e.index_at)))
                .collect();

            Ok(Replacement {
                storage,
                documents,
                tables,
                vectors,
                sync_error: None,
            })
        })();

        let mut replacement = match write_result {
            Ok(r) => r,
            Err(err) => {
                let _ = fsio::remove_file(&tmp_path);
                return Err(err);
            }
        };

        if let Err(err) = fsio::rename(&tmp_path, path) {
            let _ = fsio::remove_file(&tmp_path);
            return Err(err.into());
        }

        // The rename is durable only once the directory is synced.
        replacement.sync_error = fsio::sync_dir(containing_dir(path)).err().map(Into::into);
        drop(save_lock);

        Ok(replacement)
    }

    /// Whether a commit that failed midway has closed the store until it is reopened.
    pub fn needs_reopen(&self) -> bool {
        self.check_commit_certain().is_err()
    }

    /// Once [`needs_reopen`](Self::needs_reopen), loads the store again from its file,
    /// running log recovery, makes the commit it finds durable, and returns
    /// `true`. Otherwise does nothing. On failure reads and writes stay refused,
    /// and this can be called again.
    ///
    /// The writer lock is briefly released, and any open transaction is dropped.
    pub fn reopen_if_uncertain(&mut self) -> Result<bool, MqdbError> {
        let path = match self.storage.lock().unwrap().as_mut() {
            Some(storage) if storage.must_reopen() => {
                storage.release_lock();
                storage.path().to_path_buf()
            }
            _ => return Ok(false),
        };
        let mut fresh = Self::open(&path)?;

        if let Some(storage) = fresh.storage.lock().unwrap().as_mut() {
            storage.settle_commit()?;
        }

        fresh.load_all_blocks()?;
        fresh.load_all_indexes()?;
        fresh.store_spans = self.store_spans;
        fresh.write_session = self.write_session;
        fresh.set_auto_vacuum(self.auto_vacuum);
        fresh.set_busy_timeout(self.busy_timeout);
        fresh.attached = std::mem::take(&mut self.attached);
        *self = fresh;

        Ok(true)
    }

    /// Rewrites the backing file at `path`, reclaiming dead pages. Requires a
    /// store from [`open`](Self::open) with no transaction open.
    pub fn vacuum(&mut self, path: impl AsRef<Path>) -> Result<VacuumReport, MqdbError> {
        // The rewrite would publish uncommitted changes, and drop pages that a
        // read-only transaction may still load.
        if self.in_any_transaction() {
            return Err(MqdbError::Storage(
                "cannot vacuum while a transaction is open".into(),
            ));
        }

        let path = path.as_ref();
        let pages_before = {
            let guard = self.storage.lock().unwrap();

            if let Some(storage) = guard.as_ref() {
                // A rewrite would publish over the unsettled commit.
                storage.check_commit_certain()?;
            }

            let Some(storage) = guard.as_ref() else {
                return Err(MqdbError::Storage(
                    "vacuum requires a store opened from a file (DocumentStore::open) — \
                     this store has no backing file"
                        .into(),
                ));
            };
            if !storage.same_backing_file(path)? {
                return Err(MqdbError::Storage(format!(
                    "vacuum target {} is not the file this store was opened from — \
                     vacuum only rewrites its own backing file in place",
                    path.display()
                )));
            }

            storage.num_pages()
        };

        // Resolve symlinks so the link stays a link.
        let target = std::fs::canonicalize(path)?;
        let replacement = self.build_and_publish(&target, false, FormatVersion::CURRENT)?;
        let Replacement {
            storage,
            documents,
            tables,
            vectors,
            sync_error,
        } = replacement;

        // Keep the open handle instead of reopening.
        let previous = self
            .storage
            .lock()
            .unwrap()
            .take()
            .expect("vacuum checked that storage was open");
        let (adopted, adopt_error) = Storage::adopt_replacement(previous, storage);
        let pages_after = adopted.num_pages();
        self.must_reopen = adopted.reopen_flag();
        *self.storage.lock().unwrap() = Some(adopted);

        for doc in &mut self.docs.documents {
            if let Some((blocks, index)) = documents.get(&doc.id) {
                let doc = Arc::make_mut(doc);
                doc.blocks_at = *blocks;
                doc.index_at = *index;
            }
        }

        // Point each table and vector index at its pages in the new file.
        self.edit_committed(|catalog| {
            for (name, first, segments) in &tables {
                if let Some(state) = catalog.tables.get_mut(name).map(Arc::make_mut) {
                    state.first_row_page = *first;
                    state.last_row_page = *first;
                    state.segments = segments.clone();
                }
            }

            // A stale index was not copied.
            catalog.vector_indexes.retain(|name, state| {
                let copied = vectors.iter().find(|(n, _)| n == name);
                state.first_page = copied.map(|(_, page)| *page);
                copied.is_some()
            });
        });

        self.auto_vacuum.baseline_pages = pages_after;

        // In-memory state is consistent; report what failed.
        if let Some(err) = adopt_error.or(sync_error) {
            return Err(err);
        }

        Ok(VacuumReport {
            pages_before,
            pages_after,
        })
    }

    /// Replaces the auto-vacuum policy (see [`AutoVacuum`]).
    pub fn set_auto_vacuum(&mut self, policy: AutoVacuum) {
        let baseline = self.auto_vacuum.baseline_pages;

        self.auto_vacuum = AutoVacuum {
            baseline_pages: baseline,
            ..policy
        };
    }

    /// Vacuums the backing file if the policy says it has bloated. Skipped
    /// inside a transaction and for stores without a backing file.
    pub fn auto_vacuum(&mut self) -> Result<Option<VacuumReport>, MqdbError> {
        match self.auto_vacuum_target() {
            Some(path) => self.vacuum(&path).map(Some),
            None => Ok(None),
        }
    }

    /// Whether [`auto_vacuum`](Self::auto_vacuum) would vacuum now.
    pub fn auto_vacuum_due(&self) -> bool {
        self.auto_vacuum_target().is_some()
    }

    fn auto_vacuum_target(&self) -> Option<PathBuf> {
        if self.in_any_transaction() {
            return None;
        }

        let storage = self.storage.lock().unwrap();
        let s = storage.as_ref()?;
        let due = s.wal_header().is_none()
            && s.check_commit_certain().is_ok()
            && self.auto_vacuum.due(s.num_pages());

        due.then(|| s.path().to_path_buf())
    }

    /// Starts logging commits to `<db>.wal` (crash redo, point-in-time recovery).
    /// Fails if a log exists.
    pub fn enable_wal(&self) -> Result<crate::wal::Header, MqdbError> {
        self.storage
            .lock()
            .unwrap()
            .as_mut()
            .ok_or_else(|| MqdbError::Storage("no backing file open".into()))?
            .enable_wal()
    }

    /// The generation of the last committed state, or `None` for a store
    /// with no backing file.
    pub fn generation(&self) -> Option<crate::storage::page::Generation> {
        self.storage
            .lock()
            .unwrap()
            .as_ref()
            .map(|s| s.generation())
    }

    /// Reads and checks every reachable page without the write lock, failing on
    /// the first problem. Returns `(documents, blocks)`.
    pub fn verify(path: impl AsRef<Path>) -> Result<(usize, usize), MqdbError> {
        let found = crate::storage::integrity::inspect(path.as_ref())?;

        match found.problems.into_iter().next() {
            Some(problem) => Err(MqdbError::Storage(problem)),
            None => Ok((found.documents, found.blocks)),
        }
    }

    /// Opens `path` for reading and writing, holding its writer lock, with every
    /// block in memory. See [`open_deferred`](Self::open_deferred) to read blocks
    /// on demand, and [`OpenOptions`] to wait for the lock.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, MqdbError> {
        Self::open_within(path.as_ref(), None)
    }

    /// [`open`](Self::open), waiting for no lock past `deadline`.
    pub(super) fn open_within(path: &Path, deadline: Option<Instant>) -> Result<Self, MqdbError> {
        let mut store = Self::open_without_blocks_within(path, deadline)?;

        // A document listed with no stored blocks still opens, so a write can repair it.
        if store
            .docs
            .documents
            .iter()
            .all(|d| d.block_count == 0 || d.blocks_at.is_some())
        {
            store.load_all_blocks()?;
        }

        Ok(store)
    }

    /// [`open`](Self::open) reading the catalog only, for the `mq-db` program's
    /// statements that need no block; queries that do fail.
    #[doc(hidden)]
    pub fn open_without_blocks(path: impl AsRef<Path>) -> Result<Self, MqdbError> {
        Self::open_without_blocks_within(path.as_ref(), None)
    }

    fn open_without_blocks_within(
        path: &Path,
        deadline: Option<Instant>,
    ) -> Result<Self, MqdbError> {
        let storage = Storage::open_within(path, deadline)?;

        if !storage.file_version().is_current() {
            return Err(MqdbError::Storage(format!(
                "store file is version {} (expected {FILE_VERSION}); run `DocumentStore::migrate` \
                 (or open it once via an interactive `mq-db` command, which offers to migrate) before opening it for writes",
                storage.file_version()
            )));
        }

        Self::from_storage(storage, path)
    }

    /// [`open`](Self::open) for the base of a branch being merged or reverted,
    /// which may still be v9.
    pub(crate) fn open_merge_base(path: &Path) -> Result<Self, MqdbError> {
        Self::from_storage(Storage::open_merge_base(path)?, path)
    }

    /// Opens a v9 store and goes on writing it as v9 did, for tests of migration.
    #[doc(hidden)]
    pub fn open_as_v9(path: impl AsRef<Path>) -> Result<Self, MqdbError> {
        let mut storage = Storage::open(path.as_ref())?;
        storage.write_as_v9()?;
        Self::from_storage(storage, path.as_ref())
    }

    fn from_storage(mut storage: Storage, path: &Path) -> Result<Self, MqdbError> {
        let CatalogData {
            entries,
            custom_tables: custom_table_entries,
            content_hashes,
            views: view_entries,
            tokenizer,
            vector_indexes: vector_index_entries,
            next_document_id,
            ..
        } = storage.load_catalog()?;
        let cap = entries.len();
        let mut documents = Vec::with_capacity(cap);
        let mut max_doc_id = None;
        let mut zone_maps = decode_zone_maps(&entries)?.into_iter();

        for entry in entries {
            let zone_maps = zone_maps.next().expect("one zone map per entry");
            let document_id = entry.document_id;
            let path = entry.path.map(PathBuf::from);

            documents.push(Arc::new(Document::from_catalog_lazy(
                document_id,
                path,
                entry.num_blocks,
                zone_maps,
                entry.blocks_at,
                entry.index_at,
            )));
            max_doc_id =
                Some(max_doc_id.map_or(document_id, |cur: DocumentId| cur.max(document_id)));
        }

        let mut custom_tables = FxHashMap::default();

        for ct in custom_table_entries {
            let (rows, segments) =
                storage.read_table(ct.first_row_page, ct.num_rows, ct.columns.len())?;

            custom_tables.insert(
                ct.name,
                Arc::new(CustomTableState {
                    columns: ct.columns,
                    rows: rows.into(),
                    first_row_page: ct.first_row_page,
                    last_row_page: ct.last_row_page,
                    segments,
                    not_null: ct.not_null,
                    unique: ct.unique,
                    types: ct.types,
                    defaults: ct.defaults,
                    indexes: ct.indexes,
                }),
            );
        }

        let views: FxHashMap<String, String> =
            view_entries.into_iter().map(|v| (v.name, v.sql)).collect();

        let auto_vacuum = AutoVacuum {
            baseline_pages: storage.num_pages(),
            ..AutoVacuum::default()
        };
        let vector_indexes =
            states_from_entries(vector_index_entries, &custom_tables, storage.file_version());

        Ok(Self {
            docs: Documents::new(DocumentVersion {
                documents,
                indexes: vec![None; cap],
                content_hashes: content_hashes.into_iter().collect(),
                lazy: None,
                corpus: Default::default(),
                positions: Default::default(),
            }),
            next_doc_id: next_document_id
                .max(max_doc_id.map_or(DocumentId::new(0), DocumentId::next)),
            store_spans: true,
            tokenizer,
            must_reopen: storage.reopen_flag(),
            storage: Arc::new(Mutex::new(Some(storage))),
            source: Some(path.to_path_buf()),
            catalog: RwLock::new(Arc::new(Catalog {
                tables: custom_tables,
                views,
                vector_indexes,
            })),
            attached: Arc::default(),
            transaction: Mutex::new(None),
            read_transactions: Mutex::default(),
            transaction_ended: Default::default(),
            busy_timeout: Default::default(),
            catalog_commit: CatalogLock::default(),
            write_session: DocumentStore::new_session_id(),
            write_roots: None,
            auto_vacuum,
            access: Access::Write,
        })
    }

    /// [`open`](Self::open) without reading any block or index: documents load on
    /// demand through a second read handle until [`make_resident`](Self::make_resident),
    /// which a caller must run before changing the store.
    pub fn open_deferred(path: impl AsRef<Path>) -> Result<Self, MqdbError> {
        Self::open_deferred_within(path.as_ref(), None)
    }

    /// [`open_deferred`](Self::open_deferred), waiting for no lock past `deadline`.
    pub(super) fn open_deferred_within(
        path: &Path,
        deadline: Option<Instant>,
    ) -> Result<Self, MqdbError> {
        let mut store = Self::open_without_blocks_within(path, deadline)?;

        store.docs.lazy = Some(Arc::new(super::lazy::LazySource::new(
            Storage::open_read_only(path)?,
        )));
        Ok(store)
    }

    /// Reads a `.mq-db` file into memory without locking it; see [`ReadOnlyStore`].
    pub fn load(path: impl AsRef<Path>) -> Result<ReadOnlyStore, MqdbError> {
        let store = Self::load_catalog_with(path.as_ref(), false)?;
        Ok(ReadOnlyStore::new(store, Access::Snapshot))
    }

    /// Shared body of [`load`](Self::load) and [`open_lazy`](Self::open_lazy):
    /// with `lazy`, block data stays on disk and the read handle is kept.
    pub(super) fn load_catalog_with(path: &Path, lazy: bool) -> Result<Self, MqdbError> {
        let mut storage = Storage::open_read_only(path)?;
        let CatalogData {
            entries,
            custom_tables: custom_table_entries,
            content_hashes,
            views: view_entries,
            tokenizer,
            vector_indexes: vector_index_entries,
            next_document_id,
            ..
        } = storage.load_catalog()?;
        let cap = entries.len();
        let mut documents = Vec::with_capacity(cap);
        let mut max_doc_id = None;
        let mut zone_maps = decode_zone_maps(&entries)?.into_iter();

        for entry in entries {
            let zone_maps = zone_maps.next().expect("one zone map per entry");
            let document_id = entry.document_id;
            let path = entry.path.map(PathBuf::from);
            documents.push(Arc::new(Document::from_catalog_lazy(
                document_id,
                path,
                entry.num_blocks,
                zone_maps,
                entry.blocks_at,
                entry.index_at,
            )));
            max_doc_id =
                Some(max_doc_id.map_or(document_id, |cur: DocumentId| cur.max(document_id)));
        }

        if !lazy {
            load_missing_blocks(&mut storage, &mut documents)?;

            for doc in &mut documents {
                let doc = Arc::make_mut(doc);
                doc.blocks_at = None;
            }
        }

        let mut custom_tables = FxHashMap::default();

        for ct in custom_table_entries {
            let (rows, segments) =
                storage.read_table(ct.first_row_page, ct.num_rows, ct.columns.len())?;

            custom_tables.insert(
                ct.name,
                Arc::new(CustomTableState {
                    columns: ct.columns,
                    rows: rows.into(),
                    first_row_page: ct.first_row_page,
                    last_row_page: ct.last_row_page,
                    segments,
                    not_null: ct.not_null,
                    unique: ct.unique,
                    types: ct.types,
                    defaults: ct.defaults,
                    indexes: ct.indexes,
                }),
            );
        }

        let views: FxHashMap<String, String> =
            view_entries.into_iter().map(|v| (v.name, v.sql)).collect();
        // A read-only load drops the file handle, so read the indexes now.
        let mut vector_states =
            states_from_entries(vector_index_entries, &custom_tables, storage.file_version());

        for state in vector_states.values_mut() {
            let first_page = state
                .first_page
                .ok_or_else(|| MqdbError::Storage("vector index has no stored pages".into()))?;

            state.set_index(crate::vector::HnswIndex::from_bytes(
                &storage.read_index_bytes(first_page)?,
            )?);
        }

        Ok(Self {
            docs: Documents::new(DocumentVersion {
                documents,
                indexes: vec![None; cap],
                content_hashes: content_hashes.into_iter().collect(),
                lazy: lazy.then(|| Arc::new(super::lazy::LazySource::new(storage))),
                corpus: Default::default(),
                positions: Default::default(),
            }),
            next_doc_id: next_document_id
                .max(max_doc_id.map_or(DocumentId::new(0), DocumentId::next)),
            store_spans: true,
            tokenizer,
            must_reopen: Default::default(),
            storage: Arc::default(),
            source: Some(path.to_path_buf()),
            catalog: RwLock::new(Arc::new(Catalog {
                tables: custom_tables,
                views,
                vector_indexes: vector_states,
            })),
            attached: Arc::default(),
            transaction: Mutex::new(None),
            read_transactions: Mutex::default(),
            transaction_ended: Default::default(),
            busy_timeout: Default::default(),
            catalog_commit: CatalogLock::default(),
            write_session: DocumentStore::new_session_id(),
            write_roots: None,
            auto_vacuum: AutoVacuum::default(),
            access: Access::Write,
        })
    }

    /// Loads catalog metadata only; `blocks` stays empty.
    pub fn load_catalog_only(path: impl AsRef<Path>) -> Result<ReadOnlyStore, MqdbError> {
        let mut storage = Storage::open_read_only(path.as_ref())?;
        let CatalogData {
            entries,
            custom_tables: _custom_table_entries,
            content_hashes,
            views: _view_entries,
            tokenizer,
            vector_indexes: _vector_indexes,
            next_document_id,
            ..
        } = storage.load_catalog()?;
        let cap = entries.len();
        let mut documents = Vec::with_capacity(cap);
        let mut max_doc_id = None;
        let mut zone_maps = decode_zone_maps(&entries)?.into_iter();

        for entry in entries {
            let zone_maps = zone_maps.next().expect("one zone map per entry");
            let document_id = entry.document_id;
            let path = entry.path.map(PathBuf::from);

            documents.push(Arc::new(Document::from_catalog(
                document_id,
                path,
                entry.num_blocks,
                zone_maps,
            )));
            max_doc_id =
                Some(max_doc_id.map_or(document_id, |cur: DocumentId| cur.max(document_id)));
        }

        let store = Self {
            docs: Documents::new(DocumentVersion {
                documents,
                indexes: vec![None; cap],
                content_hashes: content_hashes.into_iter().collect(),
                lazy: None,
                corpus: Default::default(),
                positions: Default::default(),
            }),
            next_doc_id: next_document_id
                .max(max_doc_id.map_or(DocumentId::new(0), DocumentId::next)),
            store_spans: true,
            tokenizer,
            must_reopen: Default::default(),
            storage: Arc::default(),
            source: Some(path.as_ref().to_path_buf()),
            catalog: RwLock::default(),
            attached: Arc::default(),
            transaction: Mutex::new(None),
            read_transactions: Mutex::default(),
            transaction_ended: Default::default(),
            busy_timeout: Default::default(),
            catalog_commit: CatalogLock::default(),
            write_session: DocumentStore::new_session_id(),
            write_roots: None,
            auto_vacuum: AutoVacuum::default(),
            access: Access::Write,
        };

        Ok(ReadOnlyStore::new(store, Access::Catalog))
    }

    /// The file-format version at `path`, to decide whether to
    /// [`migrate`](DocumentStore::migrate).
    pub fn file_version(path: impl AsRef<Path>) -> Result<u32, MqdbError> {
        Ok(Storage::open_read_only(path.as_ref())?.file_version().get())
    }

    /// Rewrites an older-format store in the current format, rebuilding indexes.
    /// Returns the previous version; no-op if current. Atomic like [`Self::save`];
    /// copy the file first if you want a backup.
    /// A branch comes out standalone and can no longer be merged.
    pub fn migrate(path: impl AsRef<Path>) -> Result<u32, MqdbError> {
        Self::migrate_inner(path.as_ref(), false)
    }

    /// Like [`Self::migrate`], but also replays an older-format log that
    /// only its header fingerprint ties to the store. Use it once the caller has
    /// confirmed the log belongs to this store.
    pub fn migrate_replaying_legacy_log(path: impl AsRef<Path>) -> Result<u32, MqdbError> {
        Self::migrate_inner(path.as_ref(), true)
    }

    fn migrate_inner(path: &Path, replay_unproven: bool) -> Result<u32, MqdbError> {
        // Resolve symlinks so the link survives and the log is found.
        let path = &std::fs::canonicalize(path)?;
        // Hold the writer lock through the rename.
        let migration_lock = Storage::acquire_write_lock(path)?;
        let old_version = Storage::open_read_only(path)?.file_version();

        if old_version.is_current() {
            return Ok(old_version.get());
        }

        let had_wal = wal::path_for(path).exists();

        // A crash can leave one commit only in the log; fold it in first.
        storage::recover_legacy_commit(path, replay_unproven)?;

        let store = Self::load(path)?;
        let replacement = store.save_inner(path, true)?;

        // Generations restart, so keep the old log and continue logging.
        if had_wal {
            Storage::restart_wal_after_migrate(path, migration_lock, replacement)?;
        }

        Ok(old_version.get())
    }
}

/// Decodes every entry's zone map, on threads because this dominates opening a
/// store with thousands of documents.
fn decode_zone_maps(entries: &[CatalogEntry]) -> Result<Vec<crate::document::ZoneMaps>, MqdbError> {
    parallel::map(entries, 1024, |e| decode_zone_map(&e.zone_map_bytes))
        .into_iter()
        .collect()
}

const LOAD_BATCH: usize = 1024;
/// How many encoded bytes a batch holds before it is decoded.
const LOAD_BATCH_BYTES: usize = 16 << 20;
pub(super) const MIN_DOCS_PER_THREAD: usize = 64;

/// Reads `count` encoded items and decodes them on threads, in order. Only one
/// batch of encoded bytes is held at a time, and an item of `max_bytes` or more
/// is decoded on its own.
fn decode_in_batches<M: Send, R: Send>(
    count: usize,
    max_bytes: usize,
    mut read: impl FnMut(usize) -> Result<(Vec<u8>, M), MqdbError>,
    decode: impl Fn(Vec<u8>, M) -> Result<R, MqdbError> + Sync,
) -> Result<Vec<R>, MqdbError> {
    let mut out = Vec::with_capacity(count);
    let mut batch: Vec<(Vec<u8>, M)> = Vec::new();
    let mut bytes = 0;
    let mut flush = |batch: &mut Vec<(Vec<u8>, M)>, bytes: usize| {
        // Few large items are worth a thread each.
        let min_per_thread = if bytes < max_bytes / 4 {
            MIN_DOCS_PER_THREAD
        } else {
            1
        };
        let decoded =
            parallel::map_owned(std::mem::take(batch), min_per_thread, |(b, m)| decode(b, m));

        for item in decoded {
            out.push(item?);
        }

        Ok::<_, MqdbError>(())
    };

    for i in 0..count {
        let (encoded, meta) = read(i)?;
        let len = encoded.len();

        if !batch.is_empty() && (batch.len() == LOAD_BATCH || bytes + len > max_bytes) {
            flush(&mut batch, bytes)?;
            bytes = 0;
        }

        bytes += len;
        batch.push((encoded, meta));
    }

    flush(&mut batch, bytes)?;

    Ok(out)
}

/// Reads the blocks of every document that has none in memory yet.
pub(super) fn load_missing_blocks(
    storage: &mut Storage,
    documents: &mut [Arc<Document>],
) -> Result<(), MqdbError> {
    let mut missing: Vec<&mut Document> = documents
        .iter_mut()
        .filter(|d| d.blocks.is_empty() && d.block_count > 0)
        .map(Arc::make_mut)
        .collect();
    let decoded = decode_in_batches(
        missing.len(),
        LOAD_BATCH_BYTES,
        |i| {
            let doc = &missing[i];
            Ok((storage.read_block_bytes(doc.blocks_at)?, doc.block_count))
        },
        |bytes, count| decode_blocks(&bytes, count),
    )?;

    for (doc, blocks) in missing.iter_mut().zip(decoded) {
        doc.blocks = blocks;
    }

    Ok(())
}

/// Reads the persisted indexes at `pages`, in order.
pub(super) fn load_indexes(
    storage: &mut Storage,
    pages: &[BlobRef],
) -> Result<Vec<DocumentIndex>, MqdbError> {
    decode_in_batches(
        pages.len(),
        LOAD_BATCH_BYTES,
        |i| Ok((storage.read_document_index(pages[i])?, ())),
        |bytes, ()| DocumentIndex::from_bytes(&bytes),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[rstest::rstest]
    #[case(&[], 10)]
    #[case(&[3, 3, 3, 3, 3], 10)]
    #[case(&[4, 25, 4, 4, 40], 10)]
    fn batches_hold_no_more_than_the_byte_limit(#[case] sizes: &[usize], #[case] max: usize) {
        let held = AtomicUsize::new(0);
        let decoded = super::decode_in_batches(
            sizes.len(),
            max,
            |i| {
                // The item just read may wait while the batch before it is decoded.
                let before = held.fetch_add(sizes[i], Ordering::SeqCst);
                assert!(before <= max.max(sizes[i.saturating_sub(1)]));
                Ok((vec![0u8; sizes[i]], i))
            },
            |bytes, i| {
                held.fetch_sub(bytes.len(), Ordering::SeqCst);
                Ok((i, bytes.len()))
            },
        )
        .unwrap();
        let expected: Vec<_> = sizes.iter().copied().enumerate().collect();

        assert_eq!(decoded, expected);
    }
}
