//! The served store and who may use it when.

use mq_db::{DocumentStore, MqdbError};
use std::sync::{
    Arc, Mutex as StdMutex,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::{Mutex, OwnedMutexGuard, OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};
use tokio::task::{JoinError, spawn_blocking};

/// The current version of the store, the gate that every use of a version passes, and
/// the turn that changes take one at a time. The turn comes before the gate, so a
/// change waiting for another one holds up no reads.
#[derive(Clone, Default)]
pub(crate) struct SharedStore {
    /// Locked only to swap or clone the `Arc`.
    current: Arc<StdMutex<Arc<DocumentStore>>>,
    gate: Arc<RwLock<()>>,
    turn: Arc<Mutex<()>>,
}

/// The right to change the store.
pub(crate) struct Turn(#[allow(dead_code)] OwnedMutexGuard<()>);

/// The version that was current when the read began. Released before the gate, so
/// whoever closes the gate finds no version in use.
pub(crate) struct Reading {
    store: Arc<DocumentStore>,
    _gate: OwnedRwLockReadGuard<()>,
}

/// The store with nobody else using it, taken out of `current` until dropped.
pub(crate) struct Exclusive {
    store: Arc<DocumentStore>,
    current: Arc<StdMutex<Arc<DocumentStore>>>,
    _gate: OwnedRwLockWriteGuard<()>,
    _turn: Turn,
}

/// The store for a change.
pub(crate) enum ChangeGuard {
    /// Reads go on; they see the change once it is committed.
    InPlace(Reading, Turn),
    /// Reads go on with this version; the change makes the next one.
    NextVersion(Reading, Turn),
    Exclusive(Exclusive),
}

/// Exits if a change panics, since the store may be half updated.
struct AbortOnPanic;

impl Drop for AbortOnPanic {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("mq-db: panic while changing the store; aborting");
            std::process::abort();
        }
    }
}

impl SharedStore {
    pub(crate) async fn read(&self) -> Reading {
        let gate = Arc::clone(&self.gate).read_owned().await;

        Reading {
            store: Arc::clone(&self.current.lock().unwrap()),
            _gate: gate,
        }
    }

    /// Waits for the changes ahead, including the cleanup after them.
    pub(crate) async fn turn(&self) -> Turn {
        Turn(Arc::clone(&self.turn).lock_owned().await)
    }

    pub(crate) async fn exclusive(&self) -> Exclusive {
        let turn = self.turn().await;
        self.exclusive_in(turn).await
    }

    pub(crate) async fn exclusive_in(&self, turn: Turn) -> Exclusive {
        let gate = Arc::clone(&self.gate).write_owned().await;

        Exclusive {
            store: std::mem::take(&mut self.current.lock().unwrap()),
            current: Arc::clone(&self.current),
            _gate: gate,
            _turn: turn,
        }
    }

    /// The store for a change to tables, views or vector indexes.
    pub(crate) async fn for_tables(&self, turn: Turn) -> ChangeGuard {
        match self.for_documents(turn).await {
            ChangeGuard::NextVersion(store, turn) if store.is_resident() => {
                ChangeGuard::InPlace(store, turn)
            }
            guard => guard,
        }
    }

    /// The store for a change to documents.
    pub(crate) async fn for_documents(&self, turn: Turn) -> ChangeGuard {
        let store = self.read().await;

        if store.needs_reopen() {
            drop(store);
            return ChangeGuard::Exclusive(self.exclusive_in(turn).await);
        }

        ChangeGuard::NextVersion(store, turn)
    }

    /// Runs a change to tables, views or vector indexes. Once begun it runs to the
    /// end, even if the caller is dropped.
    pub(crate) async fn change_tables<T, E>(
        &self,
        guard: ChangeGuard,
        recovering: Arc<AtomicBool>,
        change: impl FnOnce(&DocumentStore) -> Result<T, E> + Send + 'static,
    ) -> Result<Result<T, E>, JoinError>
    where
        T: Send + 'static,
        E: From<MqdbError> + Send + 'static,
    {
        let (store, turn) = match guard {
            ChangeGuard::InPlace(store, turn) => (store, turn),
            guard => return self.change(guard, recovering, |s| change(s)).await,
        };
        let shared = self.clone();

        spawn_blocking(move || {
            let _abort = AbortOnPanic;
            let out = change(&store);
            shared.clean_up(store, turn, recovering, out.is_ok());
            out
        })
        .await
    }

    /// Runs any change. Once begun it runs to the end, even if the caller is dropped.
    pub(crate) async fn change<T, E>(
        &self,
        guard: ChangeGuard,
        recovering: Arc<AtomicBool>,
        change: impl FnOnce(&mut DocumentStore) -> Result<T, E> + Send + 'static,
    ) -> Result<Result<T, E>, JoinError>
    where
        T: Send + 'static,
        E: From<MqdbError> + Send + 'static,
    {
        let (mut store, turn) = match guard {
            ChangeGuard::Exclusive(guard) => return guard.change(recovering, change).await,
            ChangeGuard::InPlace(store, turn) | ChangeGuard::NextVersion(store, turn) => {
                (store, turn)
            }
        };
        let shared = self.clone();

        spawn_blocking(move || {
            let _abort = AbortOnPanic;
            let mut next = store.next_version();
            let out = next
                .make_resident()
                .map_err(E::from)
                .and_then(|()| change(&mut next));

            // Also after a failure, which leaves the documents as they were.
            store.store = Arc::new(next);
            *shared.current.lock().unwrap() = Arc::clone(&store.store);
            shared.clean_up(store, turn, recovering, out.is_ok());
            out
        })
        .await
    }

    /// Starts what a change calls for once it is over. Not awaited: the outcome is
    /// known, and reads may hold this up. The next change waits for it, as the turn
    /// moves along.
    fn clean_up(&self, store: Reading, turn: Turn, recovering: Arc<AtomicBool>, changed: bool) {
        let reopen = store.needs_reopen();
        let vacuum = changed && store.auto_vacuum_due();
        drop(store);

        if reopen {
            recovering.store(true, Ordering::SeqCst);
        }

        if reopen || vacuum {
            let shared = self.clone();

            tokio::runtime::Handle::current().spawn(async move {
                let guard = shared.exclusive_in(turn).await;
                let _ = guard.change(recovering, |_| Ok::<_, MqdbError>(())).await;
            });
        }
    }
}

impl std::ops::Deref for Reading {
    type Target = DocumentStore;

    fn deref(&self) -> &DocumentStore {
        &self.store
    }
}

impl std::ops::Deref for Exclusive {
    type Target = DocumentStore;

    fn deref(&self) -> &DocumentStore {
        &self.store
    }
}

impl std::ops::DerefMut for Exclusive {
    fn deref_mut(&mut self) -> &mut DocumentStore {
        Arc::get_mut(&mut self.store).expect("no version is in use while the gate is closed")
    }
}

impl Drop for Exclusive {
    fn drop(&mut self) {
        *self.current.lock().unwrap() = std::mem::take(&mut self.store);
    }
}

impl Exclusive {
    /// Runs any change, then the cleanup it calls for. The guard is awaited by the
    /// caller, as a blocking thread waiting for it could starve the job that holds
    /// it.
    pub(crate) async fn change<T, E>(
        mut self,
        recovering: Arc<AtomicBool>,
        change: impl FnOnce(&mut DocumentStore) -> Result<T, E> + Send + 'static,
    ) -> Result<Result<T, E>, JoinError>
    where
        T: Send + 'static,
        E: From<MqdbError> + Send + 'static,
    {
        spawn_blocking(move || {
            let _abort = AbortOnPanic;
            let out = self
                .make_resident()
                .map_err(E::from)
                .and_then(|()| change(&mut self));

            recover(&mut self, &recovering);

            if out.is_ok() {
                let _ = self.auto_vacuum();
            }

            out
        })
        .await
    }
}

/// Reloads a store left unusable by a failed commit; a no-op otherwise.
fn recover(store: &mut DocumentStore, recovering: &AtomicBool) {
    if !store.needs_reopen() {
        return;
    }

    recovering.store(true, Ordering::SeqCst);

    match store.reopen_if_uncertain() {
        Ok(_) => {
            recovering.store(false, Ordering::SeqCst);
            eprintln!("mq-db: reopened the store after a failed commit");
        }
        Err(e) => eprintln!("mq-db: cannot reopen the store after a failed commit: {e}"),
    }
}
