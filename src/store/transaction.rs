use super::*;
use crate::sql::source_changes::SourceChanges;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// How long a waiting change sleeps before it looks for an abandoned transaction.
const BUSY_POLL: Duration = Duration::from_millis(20);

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
    sources: SourceChanges,
}

/// A `READ ONLY` transaction: any number may be open beside the one that writes.
pub(crate) struct ReadTransaction {
    /// As of `BEGIN`.
    catalog: Arc<Catalog>,
    /// As in [`Transaction`].
    owner_alive: Option<Weak<()>>,
}

fn is_abandoned(owner_alive: &Option<Weak<()>>) -> bool {
    owner_alive
        .as_ref()
        .is_some_and(|alive| alive.strong_count() == 0)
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
    sources: SourceChanges,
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
    /// How long a change waits for another session's transaction to end before it
    /// fails with [`MqdbError::Busy`]; zero, the default, does not wait. A time
    /// limit on the statement applies as well. Changes to documents never wait: they
    /// hold the store exclusively, so nobody else could end the transaction.
    pub fn set_busy_timeout(&mut self, timeout: Duration) {
        self.busy_timeout = timeout;
    }

    /// Fails with [`MqdbError::Busy`] while another session's transaction is open:
    /// its changes and this one could not both be kept. Also fails in a `READ ONLY`
    /// transaction of `session`.
    pub(crate) fn check_not_busy(&self, session: u64) -> Result<(), MqdbError> {
        self.discard_abandoned();
        self.check_not_read_only(session, "change data")?;

        match self.transaction.lock().unwrap().as_ref() {
            Some(tx) if tx.owner != session => Err(MqdbError::Busy),
            _ => Ok(()),
        }
    }

    /// Fails in a `READ ONLY` transaction of `session`, which cannot do `what`.
    pub(crate) fn check_not_read_only(&self, session: u64, what: &str) -> Result<(), MqdbError> {
        if self.read_version(session).is_some() {
            return Err(MqdbError::SqlExec(format!(
                "cannot {what} in a read-only transaction"
            )));
        }

        Ok(())
    }

    /// Serializes `session`'s change with other writers. Hold until
    /// [`store_catalog`](Self::store_catalog) returns.
    pub(crate) fn lock_catalog(&self, session: u64) -> Result<CatalogGuard<'_>, MqdbError> {
        let deadline = Instant::now() + self.busy_timeout;

        loop {
            match self.check_not_busy(session) {
                Ok(()) => {
                    if let Some(guard) = self.catalog_commit.lock_within(BUSY_POLL) {
                        match self.check_not_busy(session) {
                            Ok(()) => return Ok(guard),
                            Err(MqdbError::Busy) => {}
                            Err(e) => return Err(e),
                        }
                    }
                }
                Err(MqdbError::Busy) if Instant::now() < deadline => {
                    let open = self.transaction.lock().unwrap();
                    let left = deadline.saturating_duration_since(Instant::now());

                    if open.is_some() {
                        let _ = self
                            .transaction_ended
                            .wait_timeout(open, left.min(BUSY_POLL))
                            .unwrap();
                    }
                }
                Err(e) => return Err(e),
            }

            crate::sql::limits::check()?;
        }
    }

    /// Drops transactions whose engine is gone, as nobody can end them.
    pub(crate) fn discard_abandoned(&self) {
        self.transaction
            .lock()
            .unwrap()
            .take_if(|tx| is_abandoned(&tx.owner_alive));
        self.read_transactions
            .lock()
            .unwrap()
            .retain(|_, tx| !is_abandoned(&tx.owner_alive));
    }

    /// Whether any transaction is open, `READ ONLY` ones included.
    pub(crate) fn in_any_transaction(&self) -> bool {
        self.discard_abandoned();
        self.transaction.lock().unwrap().is_some()
            || !self.read_transactions.lock().unwrap().is_empty()
    }

    /// Keeps the last commit for `session` to read until it ends the transaction.
    /// Neither waits for changes nor holds them up.
    pub(crate) fn begin_read_transaction(
        &self,
        session: u64,
        alive: Option<&Arc<()>>,
    ) -> Result<(), MqdbError> {
        self.check_none_open(session)?;
        self.discard_abandoned();

        let tx = ReadTransaction {
            catalog: self.committed(),
            owner_alive: alive.map(Arc::downgrade),
        };
        self.read_transactions.lock().unwrap().insert(session, tx);
        Ok(())
    }

    /// The version `session` reads in its `READ ONLY` transaction.
    pub(super) fn read_version(&self, session: u64) -> Option<Arc<Catalog>> {
        self.read_transactions
            .lock()
            .unwrap()
            .get(&session)
            .map(|tx| Arc::clone(&tx.catalog))
    }

    /// Ends a `READ ONLY` transaction; `false` if `session` has none.
    fn end_read_transaction(&self, session: u64) -> bool {
        self.read_transactions
            .lock()
            .unwrap()
            .remove(&session)
            .is_some()
    }

    fn check_none_open(&self, session: u64) -> Result<(), MqdbError> {
        if self.in_transaction_of(session)
            || self
                .read_transactions
                .lock()
                .unwrap()
                .contains_key(&session)
        {
            return Err(MqdbError::SqlExec(
                "a transaction is already in progress".into(),
            ));
        }

        Ok(())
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

    fn restore_documents(&mut self, saved: SavedDocuments) {
        self.documents = saved.documents;
        self.doc_indexes = vec![None; self.documents.len()];
        self.content_hashes = saved.content_hashes;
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
        self.check_none_open(session)?;
        // Not while another session is between its check and its commit.
        let _catalog_guard = self.lock_catalog(session)?;

        *self.transaction.lock().unwrap() = Some(Transaction {
            documents,
            savepoints: Vec::new(),
            catalog: self.committed(),
            owner: session,
            owner_alive: alive.map(Arc::downgrade),
            flush_pending: false,
            sources: SourceChanges::default(),
        });
        Ok(())
    }

    /// Publishes the transaction's changes and writes its Markdown files; on failure
    /// it stays open, except after [`MqdbError::CommitUncertain`].
    pub(crate) fn commit_transaction(&self, session: u64) -> Result<(), MqdbError> {
        if self.end_read_transaction(session) {
            return Ok(());
        }

        let _catalog_guard = self.catalog_commit.lock();
        let changed = match self.transaction.lock().unwrap().as_ref() {
            Some(tx) if tx.owner == session => tx
                .flush_pending
                .then(|| (Arc::clone(&tx.catalog), tx.sources.clone())),
            _ => return Err(no_transaction()),
        };

        if let Some((catalog, sources)) = changed {
            let mut next = Catalog::clone(&catalog);
            sources.write(self)?;

            if let Err(e) = self.write_catalog(&mut next, true) {
                if matches!(e, MqdbError::CommitUncertain(_)) {
                    // Only reopening tells whether it applied.
                    self.end_transaction();
                }

                return Err(sources.undo(e));
            }

            *self.catalog.write().unwrap() = Arc::new(next);
        }

        self.end_transaction();
        Ok(())
    }

    pub(crate) fn in_transaction_of(&self, session: u64) -> bool {
        matches!(
            self.transaction.lock().unwrap().as_ref(),
            Some(tx) if tx.owner == session
        )
    }

    /// Leaves `changes` for `COMMIT` to write.
    pub(crate) fn defer_source_changes(&mut self, changes: SourceChanges) {
        if let Some(tx) = self.transaction.get_mut().unwrap() {
            tx.sources.merge(changes);
        }
    }

    /// The text `COMMIT` will write to `target`, if the open transaction changed it.
    pub(crate) fn deferred_source(&self, target: &Path) -> Option<String> {
        let open = self.transaction.lock().unwrap();
        open.as_ref()?.sources.patched(target).map(str::to_string)
    }

    /// Fails while files wait for `COMMIT`: reading them again would bring back the
    /// text from before the transaction.
    pub(super) fn check_sources_written(&self) -> Result<(), MqdbError> {
        match self.transaction.lock().unwrap().as_ref() {
            Some(tx) if !tx.sources.is_empty() => Err(MqdbError::SqlExec(
                "cannot index files while a transaction has changes to Markdown files; COMMIT or ROLLBACK first".into(),
            )),
            _ => Ok(()),
        }
    }

    fn end_transaction(&self) {
        self.transaction.lock().unwrap().take();
        self.transaction_ended.notify_all();
    }

    fn take_transaction_of(&self, session: u64) -> Result<Transaction, MqdbError> {
        let _catalog_guard = self.catalog_commit.lock();
        let tx = self
            .transaction
            .lock()
            .unwrap()
            .take_if(|tx| tx.owner == session)
            .ok_or_else(no_transaction)?;
        self.transaction_ended.notify_all();
        Ok(tx)
    }

    /// Waits for a write in progress, which could otherwise publish the changes
    /// rolled back.
    pub(crate) fn rollback_transaction_tables_only(&self, session: u64) -> Result<(), MqdbError> {
        if self.end_read_transaction(session) {
            return Ok(());
        }

        self.take_transaction_of(session).map(|_| ())
    }

    pub(crate) fn rollback_transaction(&mut self, session: u64) -> Result<(), MqdbError> {
        if self.end_read_transaction(session) {
            return Ok(());
        }

        let tx = self.take_transaction_of(session)?;
        self.restore_documents(tx.documents);
        Ok(())
    }

    /// Runs `f` on the transaction of `session`, which must have one open.
    fn in_transaction<T>(
        &self,
        session: u64,
        f: impl FnOnce(&mut Transaction) -> Result<T, MqdbError>,
    ) -> Result<T, MqdbError> {
        match self.transaction.lock().unwrap().as_mut() {
            Some(tx) if tx.owner == session => f(tx),
            _ if self.read_version(session).is_some() => Err(MqdbError::SqlExec(
                "a read-only transaction has no savepoints".into(),
            )),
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
                sources: tx.sources.clone(),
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
        let _catalog_guard = self.catalog_commit.lock();
        self.in_transaction(session, |tx| {
            let at = tx.savepoint(name)?;
            tx.savepoints.truncate(at + 1);

            let saved = &tx.savepoints[at];
            tx.catalog = Arc::clone(&saved.catalog);
            tx.flush_pending = saved.flush_pending;
            tx.sources = saved.sources.clone();

            Ok(SavedDocuments {
                documents: saved.documents.documents.clone(),
                content_hashes: saved.documents.content_hashes.clone(),
            })
        })
    }

    pub(crate) fn roll_back_tables_to(&self, session: u64, name: &str) -> Result<(), MqdbError> {
        self.roll_back_catalog_to(session, name).map(|_| ())
    }

    pub(crate) fn roll_back_to(&mut self, session: u64, name: &str) -> Result<(), MqdbError> {
        let saved = self.roll_back_catalog_to(session, name)?;
        self.restore_documents(saved);
        Ok(())
    }
}
