use super::*;
use std::sync::atomic::Ordering;
use std::sync::{Arc, MutexGuard};

/// The one open transaction. Its changes are invisible to other sessions, which
/// read the committed catalog.
pub(crate) struct Transaction {
    /// As of `BEGIN`.
    documents: SavedDocuments,
    /// Oldest first.
    savepoints: Vec<Savepoint>,
    /// The version its owner sees and changes.
    pub(super) catalog: Arc<Catalog>,
    /// Session that ran `BEGIN`.
    pub(super) owner: u64,
    /// Dead once the only engine of `owner` is gone; `None` if others may continue it.
    owner_alive: Option<Weak<()>>,
    /// The owner changed something that `COMMIT` must publish.
    pub(super) flush_pending: bool,
}

/// Documents change in place, so rolling back puts these back.
struct SavedDocuments {
    documents: Vec<Arc<Document>>,
    content_hashes: FxHashMap<DocumentId, u64>,
}

/// The state of a transaction at `SAVEPOINT name`.
struct Savepoint {
    name: String,
    documents: SavedDocuments,
    catalog: Arc<Catalog>,
    flush_pending: bool,
}

impl Transaction {
    /// Position of the newest savepoint called `name`.
    fn savepoint(&self, name: &str) -> Result<usize, MqdbError> {
        self.savepoints
            .iter()
            .rposition(|s| s.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| MqdbError::SqlExec(format!("no such savepoint: {name}")))
    }
}

fn no_transaction() -> MqdbError {
    MqdbError::SqlExec("no transaction is in progress in this session".into())
}

impl DocumentStore {
    /// Fails with [`MqdbError::Busy`] while another session's transaction is open:
    /// its changes and this one could not both be kept.
    pub(crate) fn check_not_busy(&self, session: u64) -> Result<(), MqdbError> {
        self.discard_abandoned();

        match self.transaction.lock().unwrap().as_ref() {
            Some(tx) if tx.owner != session => Err(MqdbError::Busy),
            _ => Ok(()),
        }
    }

    /// Serializes `session`'s change with other writers. Hold until
    /// [`store_catalog`](Self::store_catalog) returns.
    pub(crate) fn lock_catalog(&self, session: u64) -> Result<MutexGuard<'_, ()>, MqdbError> {
        let guard = self.catalog_commit.lock().unwrap();
        self.check_not_busy(session)?;
        Ok(guard)
    }

    /// Drops a transaction whose engine is gone, as nobody can end it.
    pub(crate) fn discard_abandoned(&self) {
        self.transaction.lock().unwrap().take_if(|tx| {
            tx.owner_alive
                .as_ref()
                .is_some_and(|alive| alive.strong_count() == 0)
        });
    }

    /// Does not wait for a write in progress.
    pub(crate) fn check_commit_certain(&self) -> Result<(), MqdbError> {
        if self.must_reopen.load(Ordering::SeqCst) {
            return Err(MqdbError::ReopenRequired);
        }

        Ok(())
    }

    /// Errors if a transaction is already open.
    pub(crate) fn begin_transaction(
        &self,
        session: u64,
        alive: Option<&Arc<()>>,
    ) -> Result<(), MqdbError> {
        self.begin_with(session, alive, self.save_documents())
    }

    fn save_documents(&self) -> SavedDocuments {
        SavedDocuments {
            documents: self.documents.clone(),
            content_hashes: self.content_hashes.clone(),
        }
    }

    /// Puts `saved` back and returns the source files that write-back changed since.
    fn restore_documents(&mut self, saved: SavedDocuments) -> Vec<String> {
        let unrevertable_paths = diff_written_paths(&saved.documents, &self.documents);

        self.documents = saved.documents;
        self.doc_indexes = vec![None; self.documents.len()];
        self.content_hashes = saved.content_hashes;

        unrevertable_paths
    }

    pub(crate) fn begin_table_transaction(
        &self,
        session: u64,
        alive: Option<&Arc<()>>,
    ) -> Result<(), MqdbError> {
        let nothing = SavedDocuments {
            documents: Vec::new(),
            content_hashes: FxHashMap::default(),
        };
        self.begin_with(session, alive, nothing)
    }

    fn begin_with(
        &self,
        session: u64,
        alive: Option<&Arc<()>>,
        documents: SavedDocuments,
    ) -> Result<(), MqdbError> {
        // Not while another session is between its check and its commit.
        let _catalog_guard = self.lock_catalog(session)?;
        let mut open = self.transaction.lock().unwrap();

        if open.is_some() {
            return Err(MqdbError::SqlExec(
                "a transaction is already in progress".into(),
            ));
        }

        *open = Some(Transaction {
            documents,
            savepoints: Vec::new(),
            catalog: self.committed(),
            owner: session,
            owner_alive: alive.map(Arc::downgrade),
            flush_pending: false,
        });
        Ok(())
    }

    /// Publishes the transaction's changes; on failure it stays open, except
    /// after [`MqdbError::CommitUncertain`].
    pub(crate) fn commit_transaction(&self, session: u64) -> Result<(), MqdbError> {
        let _catalog_guard = self.catalog_commit.lock().unwrap();
        let changed = match self.transaction.lock().unwrap().as_ref() {
            Some(tx) if tx.owner == session => tx.flush_pending.then(|| Arc::clone(&tx.catalog)),
            _ => return Err(no_transaction()),
        };

        if let Some(catalog) = changed {
            let mut next = Catalog::clone(&catalog);

            if let Err(e) = self.write_catalog(&mut next, true) {
                if matches!(e, MqdbError::CommitUncertain(_)) {
                    // Only reopening tells whether it applied.
                    self.transaction.lock().unwrap().take();
                }

                return Err(e);
            }

            *self.catalog.write().unwrap() = Arc::new(next);
        }

        self.transaction.lock().unwrap().take();
        Ok(())
    }

    fn take_transaction_of(&self, session: u64) -> Result<Transaction, MqdbError> {
        let _catalog_guard = self.catalog_commit.lock().unwrap();
        self.transaction
            .lock()
            .unwrap()
            .take_if(|tx| tx.owner == session)
            .ok_or_else(no_transaction)
    }

    /// Waits for a write in progress, which could otherwise publish the changes
    /// rolled back.
    pub(crate) fn rollback_transaction_tables_only(&self, session: u64) -> Result<(), MqdbError> {
        self.take_transaction_of(session).map(|_| ())
    }

    /// Returns the source files that write-back already changed.
    pub(crate) fn rollback_transaction(&mut self, session: u64) -> Result<Vec<String>, MqdbError> {
        let tx = self.take_transaction_of(session)?;
        Ok(self.restore_documents(tx.documents))
    }

    /// Runs `f` on the transaction of `session`, which must have one open.
    fn in_transaction<T>(
        &self,
        session: u64,
        f: impl FnOnce(&mut Transaction) -> Result<T, MqdbError>,
    ) -> Result<T, MqdbError> {
        match self.transaction.lock().unwrap().as_mut() {
            Some(tx) if tx.owner == session => f(tx),
            _ => Err(no_transaction()),
        }
    }

    /// A name used before hides the earlier savepoint until this one is released.
    pub(crate) fn add_savepoint(&self, session: u64, name: &str) -> Result<(), MqdbError> {
        self.in_transaction(session, |tx| {
            tx.savepoints.push(Savepoint {
                name: name.into(),
                documents: self.save_documents(),
                catalog: Arc::clone(&tx.catalog),
                flush_pending: tx.flush_pending,
            });
            Ok(())
        })
    }

    /// Forgets the savepoint and those after it, keeping their changes.
    pub(crate) fn release_savepoint(&self, session: u64, name: &str) -> Result<(), MqdbError> {
        self.in_transaction(session, |tx| {
            let at = tx.savepoint(name)?;
            tx.savepoints.truncate(at);
            Ok(())
        })
    }

    /// Undoes tables, views and vector indexes back to the savepoint, which stays.
    /// Returns the documents to put back.
    fn roll_back_catalog_to(&self, session: u64, name: &str) -> Result<SavedDocuments, MqdbError> {
        let _catalog_guard = self.catalog_commit.lock().unwrap();
        self.in_transaction(session, |tx| {
            let at = tx.savepoint(name)?;
            tx.savepoints.truncate(at + 1);

            let saved = &tx.savepoints[at];
            tx.catalog = Arc::clone(&saved.catalog);
            tx.flush_pending = saved.flush_pending;

            Ok(SavedDocuments {
                documents: saved.documents.documents.clone(),
                content_hashes: saved.documents.content_hashes.clone(),
            })
        })
    }

    pub(crate) fn roll_back_tables_to(&self, session: u64, name: &str) -> Result<(), MqdbError> {
        self.roll_back_catalog_to(session, name).map(|_| ())
    }

    /// Returns the source files that write-back already changed.
    pub(crate) fn roll_back_to(
        &mut self,
        session: u64,
        name: &str,
    ) -> Result<Vec<String>, MqdbError> {
        let saved = self.roll_back_catalog_to(session, name)?;
        Ok(self.restore_documents(saved))
    }
}
