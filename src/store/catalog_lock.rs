//! The lock that serializes changes to the catalog. Unlike a `Mutex`, waiting for
//! it can end after a while.

use std::sync::{Condvar, Mutex, PoisonError};
use std::time::Duration;

#[derive(Default)]
pub(crate) struct CatalogLock {
    held: Mutex<bool>,
    released: Condvar,
}

/// Holds the lock until dropped.
pub(crate) struct CatalogGuard<'a>(&'a CatalogLock);

impl CatalogLock {
    pub(crate) fn lock(&self) -> CatalogGuard<'_> {
        let held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        let mut held = self
            .released
            .wait_while(held, |held| *held)
            .unwrap_or_else(PoisonError::into_inner);
        *held = true;
        CatalogGuard(self)
    }

    /// `None` if it is still held after `timeout`.
    pub(crate) fn lock_within(&self, timeout: Duration) -> Option<CatalogGuard<'_>> {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);

        // A timed wait reads the clock even when the lock is free, which panics on wasm.
        if *held {
            held = self
                .released
                .wait_timeout_while(held, timeout, |held| *held)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }

        if *held {
            return None;
        }

        *held = true;
        Some(CatalogGuard(self))
    }
}

impl Drop for CatalogGuard<'_> {
    fn drop(&mut self) {
        *self.0.held.lock().unwrap_or_else(PoisonError::into_inner) = false;
        self.0.released.notify_one();
    }
}
