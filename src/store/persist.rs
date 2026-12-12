use super::vector_indexes::states_from_entries;
use super::*;
use crate::fsio;

/// A fully written replacement file, already renamed into place.
struct Replacement {
    storage: Storage,
    documents: FxHashMap<DocumentId, (u32, u32)>,
    tables: Vec<(String, u32, Vec<crate::storage::RowSegment>)>,
    vectors: Vec<(String, u32)>,
    /// The directory sync after the rename failed.
    sync_error: Option<MqdbError>,
}

/// Creates `tmp` with `existing`'s permissions and group (when it exists) before any
/// data goes in, so a replaced store never becomes more readable.
fn create_like(tmp: &Path, existing: &Path) -> std::io::Result<()> {
    let Ok(meta) = std::fs::metadata(existing) else {
        return Ok(());
    };
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        opts.mode(meta.permissions().mode() & 0o7777);
    }
    crate::fsio::open(&opts, tmp)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        // A setgid directory gives `tmp` its own group; restore the original.
        // If that is not allowed, drop group/other access instead.
        if std::os::unix::fs::chown(tmp, None, Some(meta.gid())).is_err() {
            let mode = meta.permissions().mode() & 0o700;
            return std::fs::set_permissions(tmp, std::fs::Permissions::from_mode(mode));
        }
    }
    // After chown: it can clear setuid/setgid bits.
    std::fs::set_permissions(tmp, meta.permissions())
}

impl DocumentStore {
    /// Persist all in-memory documents to a `.mq-db` file, including secondary
    /// indexes. Writes atomically: writes to `path.tmp` then renames to `path`.
    ///
    /// Errors if `path` is the store's own open backing file (would keep
    /// writing through the old, unlinked inode); use
    /// [`vacuum`](Self::vacuum) instead.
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

    /// `write_lock_held` is used by migration, whose snapshot and replacement
    /// must be one writer-critical section rather than two separately locked
    /// operations.
    ///
    /// Returns the temp storage the new file was written through, still
    /// holding its inode lock, so [`vacuum`](Self::vacuum) can carry that
    /// lock into the reopened storage without a re-acquire gap.
    fn save_inner(&self, path: &Path, write_lock_held: bool) -> Result<Storage, MqdbError> {
        let replacement = self.build_and_publish(path, write_lock_held)?;
        match replacement.sync_error {
            Some(err) => Err(err),
            None => Ok(replacement.storage),
        }
    }

    /// Builds the replacement and renames it over `path`. A failed directory
    /// sync after the rename is returned inside the result, not as an error:
    /// the path already names the replacement, so the caller needs its handle.
    fn build_and_publish(
        &self,
        path: &Path,
        write_lock_held: bool,
    ) -> Result<Replacement, MqdbError> {
        // `save` publishes via rename, so lock a stable sidecar for the
        // whole build-and-publish window.  An already-open store holds that
        // same lock for its lifetime; do not attempt to lock it twice.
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
        let tmp_path = PathBuf::from(format!("{}.tmp", path.to_string_lossy()));
        if tmp_path.exists() {
            fsio::remove_file(&tmp_path)?;
        }

        let write_result = (|| -> Result<Replacement, MqdbError> {
            create_like(&tmp_path, path)?;
            let mut storage = Storage::create(&tmp_path)?;
            let mut entries = Vec::with_capacity(self.documents.len());

            // Phase 1: write block data
            let mut unloaded = FxHashMap::default();
            for (i, doc) in self.documents.iter().enumerate() {
                // `open` loads blocks on demand; writing the empty list would
                // erase the document.
                let doc = if doc.blocks.is_empty() && doc.block_count > 0 {
                    let mut full = doc.clone();
                    let mut guard = self.storage.lock().unwrap();
                    let source = guard.as_mut().ok_or_else(|| {
                        MqdbError::Storage(format!("document {} is not loaded", doc.id))
                    })?;
                    full.blocks = source.read_blocks(doc.first_block_page, doc.block_count)?;
                    std::borrow::Cow::Owned(full)
                } else {
                    std::borrow::Cow::Borrowed(doc)
                };
                let first_block_page = storage.write_document(&doc)?;
                entries.push(CatalogEntry {
                    document_id: doc.id,
                    path: doc.path.as_ref().map(|p| p.to_string_lossy().into_owned()),
                    first_block_page,
                    num_blocks: doc.block_count,
                    zone_map_bytes: encode_zone_map(&doc.zone_maps),
                    index_start_page: 0,
                });
                if let std::borrow::Cow::Owned(full) = doc {
                    unloaded.insert(i, full.blocks);
                }
            }

            // Phase 2: write secondary indexes
            for (i, doc) in self.documents.iter().enumerate() {
                let idx = if let Some(cached) = self.doc_indexes.get(i).and_then(|o| o.as_ref()) {
                    std::borrow::Cow::Borrowed(cached)
                } else {
                    let blocks = unloaded.get(&i).unwrap_or(&doc.blocks);
                    std::borrow::Cow::Owned(DocumentIndex::build(blocks, self.tokenizer))
                };
                let bytes = idx.to_bytes();
                entries[i].index_start_page = storage.write_index(&bytes)?;
            }

            // This writes into a brand-new file, so each table's rows are
            // written fresh here rather than reusing `first_row_page` /
            // `last_row_page` from `self`, which (if set) point into a
            // *different*, already-open backing file.
            let ct_guard = self.custom_tables.read().unwrap();
            let mut custom = Vec::with_capacity(ct_guard.len());
            let mut tables = Vec::with_capacity(ct_guard.len());
            for (name, state) in ct_guard.iter() {
                let (first_row_page, segments) = storage.write_table_segments(&state.rows, &[])?;
                let last_row_page = first_row_page;
                tables.push((name.clone(), first_row_page, segments));
                custom.push(CustomTableEntry {
                    name: name.clone(),
                    columns: state.columns.clone(),
                    first_row_page,
                    last_row_page,
                    num_rows: state.rows.len() as u32,
                });
            }
            drop(ct_guard);

            // Same reasoning for vector indexes: load each (it may still be
            // in the old file) and write it into this one.
            let mut vector_entries = Vec::new();
            let mut vectors = Vec::new();
            let states: Vec<(String, VectorIndexState)> = self
                .vector_indexes
                .read()
                .unwrap()
                .iter()
                .map(|(n, s)| (n.clone(), s.clone()))
                .collect();
            for (name, state) in states {
                let Some(index) = self.get_vector_index(&name)? else {
                    continue;
                };
                let first_page = storage.write_index(&index.to_bytes())?;
                vectors.push((name.clone(), first_page));
                vector_entries.push(crate::storage::catalog::VectorIndexEntry {
                    name,
                    table: state.table,
                    column: state.column,
                    first_page,
                    table_rows: state.table_rows,
                });
            }
            vector_entries.sort_by(|a, b| a.name.cmp(&b.name));

            storage.flush_catalog(
                &entries,
                &custom,
                &self.content_hash_pairs(),
                &self.views_entries(),
                self.tokenizer,
                &vector_entries,
            )?;
            // Everything fallible about the new file happens before the
            // rename, so a bad replacement is never published.
            let (written, ..) = storage.load_catalog()?;
            let documents = written
                .into_iter()
                .map(|e| (e.document_id, (e.first_block_page, e.index_start_page)))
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
        // A rename is only power-loss durable after the containing directory
        // is synced as well.
        replacement.sync_error = fsio::sync_dir(containing_dir(path)).err().map(Into::into);
        drop(save_lock);
        Ok(replacement)
    }

    /// Rewrites the backing `.mq-db` file at `path` from scratch (same
    /// compaction [`save`](Self::save) already does), reclaiming dead page
    /// chains left behind by [`replace_document`](Self::replace_document),
    /// `DROP TABLE`/`DROP VIEW`, and re-indexing changed files. Requires a
    /// store opened via [`open`](Self::open) (a live backing file).
    pub fn vacuum(&mut self, path: impl AsRef<Path>) -> Result<VacuumReport, MqdbError> {
        let path = path.as_ref();
        let pages_before = {
            let guard = self.storage.lock().unwrap();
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

        // Replace the file the path resolves to, so a symlinked store stays a
        // symlink to the one database.
        let target = std::fs::canonicalize(path)?;
        let replacement = self.build_and_publish(&target, false)?;
        let Replacement {
            storage,
            documents,
            tables,
            vectors,
            sync_error,
        } = replacement;

        // The path now names the replacement: carry its open handle over
        // instead of reopening, so storage is never left without a backing file.
        let previous = self
            .storage
            .lock()
            .unwrap()
            .take()
            .expect("vacuum checked that storage was open");
        let (adopted, adopt_error) = Storage::adopt_replacement(previous, storage);
        let pages_after = adopted.num_pages();
        *self.storage.lock().unwrap() = Some(adopted);

        for doc in &mut self.documents {
            if let Some((blocks, index)) = documents.get(&doc.id) {
                doc.first_block_page = *blocks;
                doc.index_start_page = *index;
            }
        }
        // Point each table and vector index at its pages in the new file.
        {
            let mut ct = self.custom_tables.write().unwrap();
            for (name, first, segments) in tables {
                if let Some(state) = ct.get_mut(&name) {
                    state.first_row_page = first;
                    state.last_row_page = first;
                    state.segments = segments;
                }
            }
        }
        {
            let mut vi = self.vector_indexes.write().unwrap();
            for (name, first_page) in vectors {
                if let Some(state) = vi.get_mut(&name) {
                    state.first_page = first_page;
                }
            }
        }

        self.auto_vacuum.baseline_pages = pages_after;
        // The in-memory state is consistent whatever happened above; report
        // what could not be completed.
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
        if self.tx_snapshot.lock().unwrap().is_some() {
            return Ok(None);
        }
        let (path, pages) = match self.storage.lock().unwrap().as_ref() {
            Some(s) if s.wal_header().is_none() => (s.path().to_path_buf(), s.num_pages()),
            _ => return Ok(None),
        };
        if !self.auto_vacuum.due(pages) {
            return Ok(None);
        }
        self.vacuum(&path).map(Some)
    }

    /// Starts the write-ahead log (`<db>.wal`) for a store opened with
    /// [`open`](Self::open): from now on every commit is logged first, which
    /// allows crash redo and point-in-time recovery. Fails if one exists.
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
    pub fn generation(&self) -> Option<u64> {
        self.storage
            .lock()
            .unwrap()
            .as_ref()
            .map(|s| s.generation())
    }

    /// Reads every page the committed catalog reaches (block chains, stored
    /// indexes, table rows, vector indexes) and checks checksums, chains and
    /// decoding, without taking the write lock. Returns `(documents, blocks)`;
    /// the first problem found is the error.
    pub fn verify(path: impl AsRef<Path>) -> Result<(usize, usize), MqdbError> {
        let mut storage = Storage::open_read_only(path.as_ref())?;
        let (entries, custom_tables, _hashes, _views, _tokenizer, vector_indexes) =
            storage.load_catalog()?;
        let mut blocks = 0usize;
        for e in &entries {
            blocks += storage.read_blocks(e.first_block_page, e.num_blocks)?.len();
            decode_zone_map(&e.zone_map_bytes)?;
            if e.index_start_page > 0 {
                let bytes = storage.read_index_bytes(e.index_start_page)?;
                crate::indexes::DocumentIndex::from_bytes(&bytes)?;
            }
        }
        for ct in &custom_tables {
            storage.read_table_rows(ct.first_row_page, ct.num_rows, ct.columns.len())?;
        }
        for v in &vector_indexes {
            crate::vector::HnswIndex::from_bytes(&storage.read_index_bytes(v.first_page)?)?;
        }
        Ok((entries.len(), blocks))
    }

    /// Open a `.mq-db` file in lazy mode: reads only catalog and zone maps.
    ///
    /// Block data is not loaded until you call
    /// [`load_all_blocks`](DocumentStore::load_all_blocks).  Secondary indexes
    /// are not built until you call
    /// [`load_all_indexes`](DocumentStore::load_all_indexes).
    pub fn open(path: impl AsRef<Path>) -> Result<Self, MqdbError> {
        let mut storage = Storage::open(path.as_ref())?;
        // Unlike `load`/`load_catalog_only` (read-only, always rebuild
        // indexes from blocks), this mode keeps `storage` open for later
        // in-place writes, which only emit current-format index bytes;
        // mixed with a legacy file's untouched ones, that would corrupt it.
        if storage.file_version() != FILE_VERSION {
            return Err(MqdbError::Storage(format!(
                "store file is version {} (expected {FILE_VERSION}); run `DocumentStore::migrate` \
                 (or open it once via an interactive `mq-db` command, which offers to migrate) before opening it for writes",
                storage.file_version()
            )));
        }
        let (
            entries,
            custom_table_entries,
            content_hashes,
            view_entries,
            tokenizer,
            vector_index_entries,
        ) = storage.load_catalog()?;
        let cap = entries.len();
        let mut documents = Vec::with_capacity(cap);
        let mut max_doc_id = None;

        for entry in entries {
            let zone_maps = decode_zone_map(&entry.zone_map_bytes)?;
            let document_id = entry.document_id;
            let path = entry.path.map(PathBuf::from);
            documents.push(Document::from_catalog_lazy(
                document_id,
                path,
                entry.num_blocks,
                zone_maps,
                entry.first_block_page,
                entry.index_start_page,
            ));
            max_doc_id =
                Some(max_doc_id.map_or(document_id, |cur: DocumentId| cur.max(document_id)));
        }

        let mut custom_tables = FxHashMap::default();
        for ct in custom_table_entries {
            let (rows, segments) =
                storage.read_table(ct.first_row_page, ct.num_rows, ct.columns.len())?;
            custom_tables.insert(
                ct.name,
                CustomTableState {
                    columns: ct.columns,
                    rows,
                    first_row_page: ct.first_row_page,
                    last_row_page: ct.last_row_page,
                    segments,
                    not_null: vec![],
                    unique: vec![],
                },
            );
        }
        let views: FxHashMap<String, String> =
            view_entries.into_iter().map(|v| (v.name, v.sql)).collect();

        let auto_vacuum = AutoVacuum {
            baseline_pages: storage.num_pages(),
            ..AutoVacuum::default()
        };
        Ok(Self {
            documents,
            next_doc_id: max_doc_id.map_or(0, |id| id.saturating_add(1)),
            store_spans: true,
            tokenizer,
            storage: Mutex::new(Some(storage)),
            doc_indexes: vec![None; cap],
            lazy: None,
            custom_tables: RwLock::new(custom_tables),
            views: RwLock::new(views),
            vector_indexes: RwLock::new(states_from_entries(vector_index_entries)),
            attached: RwLock::new(FxHashMap::default()),
            content_hashes: content_hashes.into_iter().collect(),
            tx_snapshot: Mutex::new(None),
            catalog_commit: Mutex::new(()),
            write_session: DocumentStore::new_session_id(),
            auto_vacuum,
        })
    }

    /// Load a `.mq-db` file and reconstruct the in-memory `DocumentStore`.
    ///
    /// All block data is read from disk. Secondary indexes are **not** built
    /// here: [`crate::SqlEngine`] builds them lazily on construction.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, MqdbError> {
        Self::load_catalog_with(path.as_ref(), false)
    }

    /// Shared body of [`load`](Self::load) and [`open_lazy`](Self::open_lazy):
    /// with `lazy`, block data stays on disk and the read handle is kept.
    pub(super) fn load_catalog_with(path: &Path, lazy: bool) -> Result<Self, MqdbError> {
        let mut storage = Storage::open_read_only(path)?;
        let (
            entries,
            custom_table_entries,
            content_hashes,
            view_entries,
            tokenizer,
            vector_index_entries,
        ) = storage.load_catalog()?;
        let cap = entries.len();
        let mut documents = Vec::with_capacity(cap);
        let mut max_doc_id = None;

        for entry in entries {
            let zone_maps = decode_zone_map(&entry.zone_map_bytes)?;
            let document_id = entry.document_id;
            let path = entry.path.map(PathBuf::from);
            let doc = if lazy {
                Document::from_catalog_lazy(
                    document_id,
                    path,
                    entry.num_blocks,
                    zone_maps,
                    entry.first_block_page,
                    entry.index_start_page,
                )
            } else {
                let blocks = storage.read_blocks(entry.first_block_page, entry.num_blocks)?;
                let mut doc = Document::from_parts(document_id, path, blocks, zone_maps);
                doc.index_start_page = entry.index_start_page;
                doc
            };
            documents.push(doc);
            max_doc_id =
                Some(max_doc_id.map_or(document_id, |cur: DocumentId| cur.max(document_id)));
        }

        let mut custom_tables = FxHashMap::default();
        for ct in custom_table_entries {
            let (rows, segments) =
                storage.read_table(ct.first_row_page, ct.num_rows, ct.columns.len())?;
            custom_tables.insert(
                ct.name,
                CustomTableState {
                    columns: ct.columns,
                    rows,
                    first_row_page: ct.first_row_page,
                    last_row_page: ct.last_row_page,
                    segments,
                    not_null: vec![],
                    unique: vec![],
                },
            );
        }
        let views: FxHashMap<String, String> =
            view_entries.into_iter().map(|v| (v.name, v.sql)).collect();
        // A read-only load drops the file handle, so read the indexes now.
        let mut vector_states = states_from_entries(vector_index_entries);
        for state in vector_states.values_mut() {
            state.index = Some(std::sync::Arc::new(crate::vector::HnswIndex::from_bytes(
                &storage.read_index_bytes(state.first_page)?,
            )?));
        }

        Ok(Self {
            documents,
            next_doc_id: max_doc_id.map_or(0, |id| id.saturating_add(1)),
            store_spans: true,
            tokenizer,
            storage: Mutex::new(None),
            doc_indexes: vec![None; cap],
            custom_tables: RwLock::new(custom_tables),
            views: RwLock::new(views),
            vector_indexes: RwLock::new(vector_states),
            lazy: lazy.then(|| super::lazy::LazySource::new(storage)),
            attached: RwLock::new(FxHashMap::default()),
            content_hashes: content_hashes.into_iter().collect(),
            tx_snapshot: Mutex::new(None),
            catalog_commit: Mutex::new(()),
            write_session: DocumentStore::new_session_id(),
            auto_vacuum: AutoVacuum::default(),
        })
    }

    /// Load only the catalog metadata from a `.mq-db` file, no block data.
    ///
    /// Documents have `block_count` populated from the catalog but `blocks`
    /// is empty. Useful for commands that only need zone-map metadata (e.g.
    /// `list`), avoiding the cost of deserialising all block data.
    pub fn load_catalog_only(path: impl AsRef<Path>) -> Result<Self, MqdbError> {
        let mut storage = Storage::open_read_only(path.as_ref())?;
        let (
            entries,
            _custom_table_entries,
            content_hashes,
            _view_entries,
            tokenizer,
            _vector_indexes,
        ) = storage.load_catalog()?;
        let cap = entries.len();
        let mut documents = Vec::with_capacity(cap);
        let mut max_doc_id = None;

        for entry in entries {
            let zone_maps = decode_zone_map(&entry.zone_map_bytes)?;
            let document_id = entry.document_id;
            let path = entry.path.map(PathBuf::from);
            documents.push(Document::from_catalog(
                document_id,
                path,
                entry.num_blocks,
                zone_maps,
            ));
            max_doc_id =
                Some(max_doc_id.map_or(document_id, |cur: DocumentId| cur.max(document_id)));
        }

        Ok(Self {
            documents,
            next_doc_id: max_doc_id.map_or(0, |id| id.saturating_add(1)),
            store_spans: true,
            tokenizer,
            storage: Mutex::new(None),
            doc_indexes: vec![None; cap],
            lazy: None,
            custom_tables: RwLock::new(FxHashMap::default()),
            views: RwLock::new(FxHashMap::default()),
            vector_indexes: RwLock::new(FxHashMap::default()),
            attached: RwLock::new(FxHashMap::default()),
            content_hashes: content_hashes.into_iter().collect(),
            tx_snapshot: Mutex::new(None),
            catalog_commit: Mutex::new(()),
            write_session: DocumentStore::new_session_id(),
            auto_vacuum: AutoVacuum::default(),
        })
    }

    /// The on-disk file-format version at `path`, without loading the
    /// catalog. Use this to decide whether [`DocumentStore::migrate`] is
    /// needed before calling [`DocumentStore::open`].
    pub fn file_version(path: impl AsRef<Path>) -> Result<u32, MqdbError> {
        Ok(Storage::open_read_only(path.as_ref())?.file_version())
    }

    /// Rewrites a store written by an older but still-recognised file
    /// format (see `storage::page`) in the current format, rebuilding every
    /// document's secondary index (including any index sections added since
    /// that version) from its stored blocks. Returns the version the file
    /// was in before migrating; a no-op if it was already current.
    ///
    /// This does not touch the original bytes in place, like [`Self::save`],
    /// it writes a new file to `<path>.tmp` and renames it over `path`, so a
    /// failure or interruption midway leaves the original file untouched.
    /// Callers that want a backup of the pre-migration file should copy it
    /// before calling this.
    pub fn migrate(path: impl AsRef<Path>) -> Result<u32, MqdbError> {
        Self::migrate_inner(path.as_ref(), false)
    }

    /// Like [`Self::migrate`], but also replays a v8 log that only its
    /// header fingerprint ties to the store. Use it once the caller has
    /// confirmed the log belongs to this store.
    pub fn migrate_replaying_legacy_log(path: impl AsRef<Path>) -> Result<u32, MqdbError> {
        Self::migrate_inner(path.as_ref(), true)
    }

    fn migrate_inner(path: &Path, replay_unproven: bool) -> Result<u32, MqdbError> {
        // Work on what the path resolves to, so a symlink survives the rewrite
        // and the log stays where `wal::path_for` looks for it.
        let path = &std::fs::canonicalize(path)?;
        // Keep the writer lock from reading the old snapshot through the
        // final rename, otherwise another writer could be silently replaced.
        let migration_lock = Storage::acquire_write_lock(path)?;
        let old_version = Storage::open_read_only(path)?.file_version();
        if old_version == FILE_VERSION {
            return Ok(old_version);
        }
        let had_wal = crate::wal::path_for(path).exists();
        // A crash can leave one v8 commit only in the log; fold it in first.
        crate::storage::recover_legacy_commit(path, replay_unproven)?;
        let store = Self::load(path)?;
        let replacement = store.save_inner(path, true)?;
        // The rewrite restarts generations; keep the old log for restore and
        // keep logging if it was on.
        if had_wal {
            Storage::restart_wal_after_migrate(path, migration_lock, replacement)?;
        }
        Ok(old_version)
    }
}
