//! Cooperative query cancellation.

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

thread_local! {
    static FLAG: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
}

/// Row loops stop early on this; the partial result is discarded by
/// `execute_parsed`. Never check it while building a cache that outlives the query.
pub(super) fn cancelled() -> bool {
    FLAG.with(|f| {
        f.borrow()
            .as_ref()
            .is_some_and(|f| f.load(Ordering::Relaxed))
    })
}

pub(super) struct CancelScope(Option<Arc<AtomicBool>>);

impl CancelScope {
    pub(super) fn enter(flag: Arc<AtomicBool>) -> Self {
        Self(FLAG.with(|f| f.replace(Some(flag))))
    }
}

impl Drop for CancelScope {
    fn drop(&mut self) {
        FLAG.with(|f| *f.borrow_mut() = self.0.take());
    }
}
