use super::vector_indexes::persist_unsaved_vector_indexes;
use super::*;
use std::sync::{Arc, MutexGuard};

fn no_transaction() -> MqdbError {
    MqdbError::SqlExec("no transaction is in progress in this session".into())
}

impl DocumentStore {
    /// Fails with [`MqdbError::Busy`] while another session's transaction is open:
    /// a flush publishes the whole catalog, its uncommitted changes included.
    pub(crate) fn check_not_busy(&self, session: u64) -> Result<(), MqdbError> {
        self.try_reap_abandoned();

        match self.tx_snapshot.lock().unwrap().as_ref() {
            Some(tx) if tx.owner != session => Err(MqdbError::Busy),
            _ => Ok(()),
        }
    }

    /// Serializes `session`'s change with other writers. Hold until it is flushed
    /// or undone.
    pub(crate) fn lock_catalog(&self, session: u64) -> Result<MutexGuard<'_, ()>, MqdbError> {
        let guard = self.catalog_commit.lock().unwrap();

        self.reap_abandoned(&guard);
        self.check_not_busy(session)?;
        Ok(guard)
    }

    fn take_snapshot_of(&self, session: u64) -> Result<TxSnapshot, MqdbError> {
        self.tx_snapshot
            .lock()
            .unwrap()
            .take_if(|tx| tx.owner == session)
            .ok_or_else(no_transaction)
    }

    /// Rolls back a transaction whose engine is gone, as nobody can end it. The
    /// caller holds `catalog_commit`.
    fn reap_abandoned(&self, _held: &MutexGuard<'_, ()>) {
        let abandoned = self.tx_snapshot.lock().unwrap().take_if(|tx| {
            tx.owner_alive
                .as_ref()
                .is_some_and(|alive| alive.strong_count() == 0)
        });

        if let Some(snapshot) = abandoned {
            self.restore_tables(snapshot);
        }
    }

    /// [`reap_abandoned`](Self::reap_abandoned), unless a writer is at work.
    pub(crate) fn try_reap_abandoned(&self) {
        if let Ok(guard) = self.catalog_commit.try_lock() {
            self.reap_abandoned(&guard);
        }
    }

    fn restore_tables(&self, snapshot: TxSnapshot) {
        // Nothing of the transaction was published, so disk needs no undo.
        *self.custom_tables.write().unwrap() = snapshot.custom_tables;
        *self.views.write().unwrap() = snapshot.views;
        *self.vector_indexes.write().unwrap() = snapshot.vector_indexes;
    }

    pub(crate) fn check_commit_certain(&self) -> Result<(), MqdbError> {
        match self.storage.lock().unwrap().as_ref() {
            Some(storage) => storage.check_commit_certain(),
            None => Ok(()),
        }
    }

    /// Snapshots state for rollback. Errors if a transaction is already open.
    pub(crate) fn begin_transaction(
        &self,
        session: u64,
        alive: Option<&Arc<()>>,
    ) -> Result<(), MqdbError> {
        self.snapshot_for(
            session,
            alive,
            self.documents.clone(),
            self.content_hashes.clone(),
        )
    }

    pub(crate) fn begin_table_transaction(
        &self,
        session: u64,
        alive: Option<&Arc<()>>,
    ) -> Result<(), MqdbError> {
        self.snapshot_for(session, alive, Vec::new(), FxHashMap::default())
    }

    fn snapshot_for(
        &self,
        session: u64,
        alive: Option<&Arc<()>>,
        documents: Vec<Document>,
        content_hashes: FxHashMap<DocumentId, u64>,
    ) -> Result<(), MqdbError> {
        // Snapshot must not observe a writer's half-applied mutation.
        let catalog_guard = self.catalog_commit.lock().unwrap();

        self.reap_abandoned(&catalog_guard);

        let mut guard = self.tx_snapshot.lock().unwrap();

        match guard.as_ref() {
            Some(tx) if tx.owner == session => {
                return Err(MqdbError::SqlExec(
                    "a transaction is already in progress".into(),
                ));
            }
            Some(_) => return Err(MqdbError::Busy),
            None => {}
        }

        *guard = Some(TxSnapshot {
            documents,
            custom_tables: self.custom_tables.read().unwrap().clone(),
            views: self.views.read().unwrap().clone(),
            vector_indexes: self.vector_indexes.read().unwrap().clone(),
            content_hashes,
            owner: session,
            owner_alive: alive.map(Arc::downgrade),
            flush_pending: false,
        });
        Ok(())
    }

    /// Publishes deferred changes; on failure the transaction stays open,
    /// except after [`MqdbError::CommitUncertain`].
    pub(crate) fn commit_transaction(&self, session: u64) -> Result<(), MqdbError> {
        let _catalog_guard = self.catalog_commit.lock().unwrap();
        let pending = match self.tx_snapshot.lock().unwrap().as_ref() {
            Some(tx) if tx.owner == session => tx.flush_pending,
            _ => return Err(no_transaction()),
        };

        if pending && let Err(e) = self.write_catalog(true) {
            if matches!(e, MqdbError::CommitUncertain(_)) {
                // Rolling back could contradict what recovery replays.
                self.tx_snapshot.lock().unwrap().take();
            }

            return Err(e);
        }

        self.tx_snapshot.lock().unwrap().take();
        Ok(())
    }

    /// Whether `session` owns the open transaction, deferring its flush to `COMMIT`.
    fn defer_to_commit(&self, session: u64) -> bool {
        match self.tx_snapshot.lock().unwrap().as_mut() {
            Some(tx) if tx.owner == session => {
                tx.flush_pending = true;
                true
            }
            _ => false,
        }
    }

    pub(crate) fn rollback_transaction_tables_only(&self, session: u64) -> Result<(), MqdbError> {
        // Hold across snapshot take and restore, or a concurrent commit is lost.
        let _catalog_guard = self.catalog_commit.lock().unwrap();
        let snapshot = self.take_snapshot_of(session)?;

        self.restore_tables(snapshot);

        Ok(())
    }

    pub(crate) fn rollback_transaction(&mut self, session: u64) -> Result<Vec<String>, MqdbError> {
        // Guarded as in `rollback_transaction_tables_only`.
        let _catalog_guard = self.catalog_commit.lock().unwrap();
        let snapshot = self.take_snapshot_of(session)?;

        let unrevertable_paths = diff_written_paths(&snapshot.documents, &self.documents);

        self.documents = snapshot.documents;
        self.doc_indexes = vec![None; self.documents.len()];
        self.content_hashes = snapshot.content_hashes;
        *self.custom_tables.write().unwrap() = snapshot.custom_tables;
        *self.views.write().unwrap() = snapshot.views;
        *self.vector_indexes.write().unwrap() = snapshot.vector_indexes;

        Ok(unrevertable_paths)
    }

    /// Publishes tables, views and vector indexes as a new catalog; no-op in
    /// memory. Unsaved rows and indexes are written out. Inside the session's own
    /// transaction, publishing waits for `COMMIT`.
    pub(crate) fn flush_catalog_to_storage(&self) -> Result<(), MqdbError> {
        self.flush_catalog_for(self.write_session)
    }

    pub(crate) fn flush_catalog_for(&self, session: u64) -> Result<(), MqdbError> {
        self.check_not_busy(session)?;
        let publish = !self.defer_to_commit(session);
        self.write_catalog(publish)
    }

    /// Writes unsaved rows and indexes; with `publish`, also catalog and superblock.
    fn write_catalog(&self, publish: bool) -> Result<(), MqdbError> {
        let mut guard = self.storage.lock().unwrap();

        if let Some(storage) = guard.as_mut() {
            // Also rejects changes that append no page, deferred ones included.
            storage.check_commit_certain()?;
            let entries = self.catalog_entries();
            let custom = persist_unsaved_table_rows(storage, &self.custom_tables)?;
            let vector = persist_unsaved_vector_indexes(storage, &self.vector_indexes)?;

            if !publish {
                return Ok(());
            }

            storage.flush_catalog(&CatalogRef {
                entries: &entries,
                custom_tables: &custom,
                content_hashes: &self.content_hash_pairs(),
                views: &self.views_entries(),
                tokenizer: self.tokenizer,
                vector_indexes: &vector,
            })?;
        }

        Ok(())
    }

    /// Persists `table_name`'s changed segments only, so `INSERT` cost scales with
    /// the new rows.
    pub(crate) fn append_table_rows_to_storage(
        &self,
        table_name: &str,
        _new_rows: &[Vec<crate::storage::codec::Cell>],
        session: u64,
    ) -> Result<(), MqdbError> {
        self.check_not_busy(session)?;
        let publish = !self.defer_to_commit(session);
        let mut guard = self.storage.lock().unwrap();
        let storage = match guard.as_mut() {
            Some(s) => s,
            None => return Ok(()),
        };

        let mut previous = None;
        {
            let mut ct_guard = self.custom_tables.write().unwrap();

            if let Some(state) = ct_guard.get_mut(table_name) {
                previous = Some((
                    state.first_row_page,
                    state.last_row_page,
                    state.segments.clone(),
                ));
                // Only new segments and the directory are appended; nothing is patched.
                let (first, segments) =
                    storage.write_table_segments(&state.rows, &state.segments)?;
                state.first_row_page = first;
                state.last_row_page = first;
                state.segments = segments;
            }
        }

        let result = self.publish_appended_catalog(storage, publish);

        if result.is_err()
            && let Some((first, last, segments)) = previous
            && let Some(state) = self.custom_tables.write().unwrap().get_mut(table_name)
        {
            // Keep the pointers consistent with the rows the caller rolls back.
            state.first_row_page = first;
            state.last_row_page = last;
            state.segments = segments;
        }
        result
    }

    fn publish_appended_catalog(
        &self,
        storage: &mut Storage,
        publish: bool,
    ) -> Result<(), MqdbError> {
        let entries = self.catalog_entries();
        let ct_guard = self.custom_tables.read().unwrap();
        let custom: Vec<CustomTableEntry> = ct_guard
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
            .collect();
        drop(ct_guard);

        let vector = persist_unsaved_vector_indexes(storage, &self.vector_indexes)?;

        if !publish {
            return Ok(());
        }

        storage.flush_catalog(&CatalogRef {
            entries: &entries,
            custom_tables: &custom,
            content_hashes: &self.content_hash_pairs(),
            views: &self.views_entries(),
            tokenizer: self.tokenizer,
            vector_indexes: &vector,
        })?;
        Ok(())
    }

    pub(crate) fn rollback_appended_rows(&self, table_name: &str, count: usize) {
        if count == 0 {
            return;
        }

        let mut guard = self.custom_tables.write().unwrap();

        if let Some(state) = guard.get_mut(table_name) {
            let new_len = state.rows.len().saturating_sub(count);
            state.rows = state.rows.iter().take(new_len).cloned().collect();
            crate::storage::RowSegment::truncate(&mut state.segments, new_len);
        }
    }
}
