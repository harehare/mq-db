//! Custom tables, views and vector indexes as immutable versions: readers keep
//! the one they started with while a writer prepares and publishes the next.

use super::vector_indexes::persist_unsaved_vector_indexes;
use super::*;
use crate::source_changes::SourceChanges;
use std::sync::Arc;

/// One version. Cloning is cheap: rows and indexes are shared.
#[derive(Clone, Default)]
pub(crate) struct Catalog {
    pub tables: FxHashMap<String, Arc<CustomTableState>>,
    /// Name → `SELECT` text, run on every reference.
    pub views: FxHashMap<String, String>,
    /// HNSW indexes over custom-table columns, by index name.
    pub vector_indexes: FxHashMap<String, VectorIndexState>,
}

impl Catalog {
    pub fn table(&self, name: &str) -> Result<&Arc<CustomTableState>, MqdbError> {
        self.tables
            .get(name)
            .ok_or_else(|| MqdbError::SqlExec(format!("unknown table: {name}")))
    }

    /// The table to change, whose rows are written by the next
    /// [`DocumentStore::store_catalog`].
    pub fn table_mut(&mut self, name: &str) -> Result<&mut CustomTableState, MqdbError> {
        let state = self
            .tables
            .get_mut(name)
            .map(Arc::make_mut)
            .ok_or_else(|| MqdbError::SqlExec(format!("unknown table: {name}")))?;
        state.first_row_page = None;
        state.last_row_page = None;
        Ok(state)
    }

    fn view_entries(&self) -> Vec<ViewEntry> {
        self.views
            .iter()
            .map(|(name, sql)| ViewEntry {
                name: name.clone(),
                sql: sql.clone(),
            })
            .collect()
    }
}

/// Writes the segments of changed tables, then builds all catalog entries.
fn persist_unsaved_table_rows(
    storage: &mut Storage,
    tables: &mut FxHashMap<String, Arc<CustomTableState>>,
) -> Result<Vec<CustomTableEntry>, MqdbError> {
    for state in tables.values_mut() {
        if state.first_row_page.is_none() && !state.rows.is_empty() {
            let (first, segments) = storage.write_table_segments(&state.rows, &state.segments)?;
            let state = Arc::make_mut(state);
            state.first_row_page = first;
            state.last_row_page = first;
            state.segments = segments;
        }
    }

    Ok(tables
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
            defaults: state.defaults.clone(),
            indexes: state.indexes.clone(),
        })
        .collect())
}

impl DocumentStore {
    /// The last committed version.
    pub(crate) fn committed(&self) -> Arc<Catalog> {
        Arc::clone(&self.catalog.read().unwrap())
    }

    /// What `session` sees: its own open transaction, else the last commit. A
    /// `READ ONLY` transaction sees the last commit before it.
    pub(crate) fn catalog_for(&self, session: u64) -> Arc<Catalog> {
        if let Some(tx) = self.transaction.lock().unwrap().as_ref()
            && tx.owner == session
        {
            return Arc::clone(&tx.catalog);
        }

        self.read_version(session)
            .unwrap_or_else(|| self.committed())
    }

    /// Makes `next` the version `session` sees: published at once, or inside its
    /// transaction only held, to be written and published by `COMMIT`. On failure
    /// nothing changes. The caller holds [`lock_catalog`](Self::lock_catalog).
    pub(crate) fn store_catalog(&self, session: u64, next: Catalog) -> Result<(), MqdbError> {
        self.store_catalog_and_files(session, next, SourceChanges::default())
    }

    /// [`store_catalog`](Self::store_catalog) that also replaces Markdown files, at
    /// the time `next` is published.
    pub(super) fn store_catalog_and_files(
        &self,
        session: u64,
        mut next: Catalog,
        sources: SourceChanges,
    ) -> Result<(), MqdbError> {
        self.check_not_busy(session)?;
        let in_transaction = self.transaction.lock().unwrap().is_some();

        // A transaction's rows are written once, by `COMMIT`.
        if in_transaction {
            if let Some(storage) = self.storage.lock().unwrap().as_ref() {
                storage.check_commit_certain()?;
            }
        } else {
            self.write_catalog(&mut next, &sources)?;
        }

        let next = Arc::new(next);

        match self.transaction.lock().unwrap().as_mut() {
            Some(tx) => {
                tx.catalog = next;
                tx.flush_pending = true;
                tx.sources.merge(sources);
            }
            None => *self.catalog.write().unwrap() = next,
        }

        Ok(())
    }

    /// Publishes changed documents along with the catalog; no-op in memory.
    pub(crate) fn flush_catalog_to_storage(&self) -> Result<(), MqdbError> {
        let next = Catalog::clone(&self.catalog_for(self.write_session));
        self.store_catalog(self.write_session, next)
    }

    /// Writes unsaved rows and indexes, the catalog, superblock and the Markdown
    /// files in `sources`.
    pub(super) fn write_catalog(
        &self,
        next: &mut Catalog,
        sources: &SourceChanges,
    ) -> Result<(), MqdbError> {
        let mut guard = self.storage.lock().unwrap();
        let Some(storage) = guard.as_mut() else {
            return sources.write().map_err(|e| e.error);
        };

        // Also rejects changes that append no page, deferred ones included.
        storage.check_commit_certain()?;
        let custom = persist_unsaved_table_rows(storage, &mut next.tables)?;
        let vector = persist_unsaved_vector_indexes(storage, next)?;

        let catalog = CatalogRef {
            entries: &self.catalog_entries(),
            custom_tables: &custom,
            content_hashes: &content_hash_pairs(&self.docs),
            views: &next.view_entries(),
            tokenizer: self.tokenizer,
            vector_indexes: &vector,
            next_document_id: self.next_doc_id,
        };
        storage.flush_catalog_and_files(&catalog, sources)?;

        Ok(())
    }

    pub(super) fn committed_view_entries(&self) -> Vec<ViewEntry> {
        self.committed().view_entries()
    }

    /// Changes the committed version in memory only. No transaction may be open:
    /// it would not see the change, and its `COMMIT` would undo it.
    pub(super) fn edit_committed(&self, edit: impl FnOnce(&mut Catalog)) {
        debug_assert!(self.transaction.lock().unwrap().is_none());
        edit(Arc::make_mut(&mut self.catalog.write().unwrap()));
    }

    /// Changes what the write session sees, in memory only: its open transaction,
    /// else the committed version.
    pub(super) fn edit_as_writer(
        &mut self,
        edit: impl FnOnce(&mut Catalog),
    ) -> Result<(), MqdbError> {
        self.check_not_busy(self.write_session)?;

        match self.transaction.get_mut().unwrap() {
            Some(tx) => {
                edit(Arc::make_mut(&mut tx.catalog));
                tx.flush_pending = true;
            }
            None => self.edit_committed(edit),
        }

        Ok(())
    }

    /// Appends to a table behind the back of its indexes.
    #[cfg(test)]
    pub(crate) fn push_row_for_test(&self, table: &str, row: Vec<crate::storage::codec::Cell>) {
        self.edit_committed(|c| c.table_mut(table).unwrap().rows.push(row));
    }
}
