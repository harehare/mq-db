//! Per-operator runtime stats collected for `EXPLAIN ANALYZE`.

use crate::platform::Instant;
use std::cell::RefCell;
use std::time::Duration;

pub(super) struct OpStat {
    pub op: &'static str,
    pub rows: u64,
    pub elapsed: Duration,
    pub detail: String,
}

thread_local! {
    static STATS: RefCell<Option<Vec<OpStat>>> = const { RefCell::new(None) };
}

pub(super) fn active() -> bool {
    STATS.with(|s| s.borrow().is_some())
}

pub(super) fn record(op: &'static str, rows: u64, elapsed: Duration, detail: String) {
    STATS.with(|s| {
        if let Some(v) = s.borrow_mut().as_mut() {
            v.push(OpStat {
                op,
                rows,
                elapsed,
                detail,
            });
        }
    });
}

/// Starts collection; restores the previous state on drop.
pub(super) struct Session(Option<Vec<OpStat>>);

impl Session {
    pub(super) fn start() -> Self {
        Self(STATS.with(|s| s.borrow_mut().replace(Vec::new())))
    }

    pub(super) fn take(&self) -> Vec<OpStat> {
        STATS.with(|s| s.borrow_mut().replace(Vec::new()).unwrap_or_default())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        STATS.with(|s| *s.borrow_mut() = self.0.take());
    }
}

/// Times a phase; no-op unless collecting.
pub(super) struct Timer(Option<Instant>);

impl Timer {
    pub(super) fn start() -> Self {
        Self(active().then(Instant::now))
    }

    pub(super) fn disabled() -> Self {
        Self(None)
    }

    pub(super) fn finish(self, op: &'static str, rows: u64, detail: impl FnOnce() -> String) {
        if let Some(t) = self.0 {
            record(op, rows, t.elapsed(), detail());
        }
    }
}
