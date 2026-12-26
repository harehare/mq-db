use super::*;
use std::sync::atomic::Ordering;
use std::sync::{Arc, MutexGuard};

/// The one open transaction. Its changes are invisible to other sessions, which
/// read the committed catalog.
pub(crate) struct Transaction {
    /// As of `BEGIN`; documents change in place, so `ROLLBACK` puts these back.
    documents: Vec<Arc<Document>>,
    content_hashes: FxHashMap<DocumentId, u64>,
    /// The version its owner sees and changes.
    pub(super) catalog: Arc<Catalog>,
    /// Session that ran `BEGIN`.
    pub(super) owner: u64,
    /// Dead once the only engine of `owner` is gone; `None` if others may continue it.
    owner_alive: Option<Weak<()>>,
    /// The owner changed something that `COMMIT` must publish.
    pub(super) flush_pending: bool,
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
        self.begin_with(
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
        self.begin_with(session, alive, Vec::new(), FxHashMap::default())
    }

    fn begin_with(
        &self,
        session: u64,
        alive: Option<&Arc<()>>,
        documents: Vec<Arc<Document>>,
        content_hashes: FxHashMap<DocumentId, u64>,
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
            content_hashes,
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
        self.transaction
            .lock()
            .unwrap()
            .take_if(|tx| tx.owner == session)
            .ok_or_else(no_transaction)
    }

    pub(crate) fn rollback_transaction_tables_only(&self, session: u64) -> Result<(), MqdbError> {
        self.take_transaction_of(session).map(|_| ())
    }

    /// Returns the source files that write-back already changed.
    pub(crate) fn rollback_transaction(&mut self, session: u64) -> Result<Vec<String>, MqdbError> {
        let tx = self.take_transaction_of(session)?;
        let unrevertable_paths = diff_written_paths(&tx.documents, &self.documents);

        self.documents = tx.documents;
        self.doc_indexes = vec![None; self.documents.len()];
        self.content_hashes = tx.content_hashes;

        Ok(unrevertable_paths)
    }
}
