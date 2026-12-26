//! The served store and who may use it when.

use mq_db::{DocumentStore, MqdbError};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::{
    Mutex, OwnedMutexGuard, OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock, RwLockReadGuard,
};
use tokio::task::{JoinError, spawn_blocking};

/// The store and the turn that changes take one at a time. The turn comes before
/// the store lock, so a change waiting for another one holds up no reads.
#[derive(Clone, Default)]
pub(crate) struct SharedStore {
    store: Arc<RwLock<DocumentStore>>,
    turn: Arc<Mutex<()>>,
}

/// The right to change the store.
pub(crate) struct Turn(#[allow(dead_code)] OwnedMutexGuard<()>);

/// The store with nobody else using it. The store is released before the turn.
pub(crate) struct Exclusive {
    store: OwnedRwLockWriteGuard<DocumentStore>,
    _turn: Turn,
}

/// The store for a change to tables, views or vector indexes.
pub(crate) enum TableGuard {
    /// Reads go on; they see the change once it is committed.
    Shared(OwnedRwLockReadGuard<DocumentStore>, Turn),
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
    pub(crate) async fn read(&self) -> RwLockReadGuard<'_, DocumentStore> {
        self.store.read().await
    }

    pub(crate) async fn read_owned(&self) -> OwnedRwLockReadGuard<DocumentStore> {
        Arc::clone(&self.store).read_owned().await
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
        Exclusive {
            store: Arc::clone(&self.store).write_owned().await,
            _turn: turn,
        }
    }

    pub(crate) async fn for_tables(&self, turn: Turn) -> TableGuard {
        let store = self.read_owned().await;

        // Loading the documents and reopening replace what reads use.
        if store.is_resident() && !store.needs_reopen() {
            return TableGuard::Shared(store, turn);
        }

        drop(store);
        TableGuard::Exclusive(self.exclusive_in(turn).await)
    }

    /// Runs a change to tables, views or vector indexes. Once begun it runs to the
    /// end, even if the caller is dropped.
    pub(crate) async fn change_tables<T, E>(
        &self,
        guard: TableGuard,
        recovering: Arc<AtomicBool>,
        change: impl FnOnce(&DocumentStore) -> Result<T, E> + Send + 'static,
    ) -> Result<Result<T, E>, JoinError>
    where
        T: Send + 'static,
        E: From<MqdbError> + Send + 'static,
    {
        let (store, turn) = match guard {
            TableGuard::Exclusive(guard) => {
                return guard.change(recovering, |s| change(s)).await;
            }
            TableGuard::Shared(store, turn) => (store, turn),
        };
        let shared = self.clone();

        spawn_blocking(move || {
            let _abort = AbortOnPanic;
            let out = change(&store);
            let reopen = store.needs_reopen();
            let vacuum = out.is_ok() && store.auto_vacuum_due();
            drop(store);

            if reopen {
                recovering.store(true, Ordering::SeqCst);
            }

            // Not awaited: the outcome is known, and reads may hold this up. The
            // next change waits for it, as the turn moves along.
            if reopen || vacuum {
                tokio::runtime::Handle::current().spawn(async move {
                    let guard = shared.exclusive_in(turn).await;
                    let _ = guard.change(recovering, |_| Ok::<_, MqdbError>(())).await;
                });
            }

            out
        })
        .await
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
        &mut self.store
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
