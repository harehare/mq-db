//! Cooperative query cancellation.

use std::cell::{Cell, RefCell};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

thread_local! {
    static FLAG: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
    // Set once a statement starts applying its change; nothing may stop it then.
    static COMMITTED: Cell<bool> = const { Cell::new(false) };
    // Sticky, so loops don't resume between two polls of the flag.
    static SEEN: Cell<bool> = const { Cell::new(false) };
}

pub(super) fn committed() -> bool {
    COMMITTED.get()
}

pub(super) fn set_committed() {
    COMMITTED.set(true);
}

/// Scopes [`committed`] to one statement.
pub(super) struct CommitScope(bool);

impl CommitScope {
    pub(super) fn enter() -> Self {
        Self(COMMITTED.replace(false))
    }
}

impl Drop for CommitScope {
    fn drop(&mut self) {
        COMMITTED.set(self.0);
    }
}

/// Row loops stop early on this; the partial result must never be returned or
/// applied. Never check it while building a cache that outlives the query.
pub(super) fn cancelled() -> bool {
    if committed() {
        return false;
    }

    let cancelled = SEEN.get()
        || FLAG.with(|f| {
            f.borrow()
                .as_ref()
                .is_some_and(|f| f.load(Ordering::Relaxed))
        });
    SEEN.set(cancelled);
    cancelled
}

/// The running statement's cancel flag, to carry to a thread working for it.
pub(super) fn current_flag() -> Option<Arc<AtomicBool>> {
    FLAG.with(|f| f.borrow().clone())
}

/// Whether this statement has already observed its cancellation.
pub(super) fn seen_cancelled() -> bool {
    SEEN.get()
}

pub(super) struct CancelScope(Option<Arc<AtomicBool>>, bool);

impl CancelScope {
    pub(super) fn enter(flag: Arc<AtomicBool>) -> Self {
        Self(FLAG.with(|f| f.replace(Some(flag))), SEEN.replace(false))
    }
}

impl Drop for CancelScope {
    fn drop(&mut self) {
        FLAG.with(|f| *f.borrow_mut() = self.0.take());
        SEEN.set(self.1);
    }
}
