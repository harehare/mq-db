//! Process-wide storage and scan counters, exported by `mq-db serve`.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Duration;

/// How often something ran and how long it took in total.
pub(crate) struct Timer {
    count: AtomicU64,
    nanos: AtomicU64,
}

impl Timer {
    const fn new() -> Self {
        Self {
            count: AtomicU64::new(0),
            nanos: AtomicU64::new(0),
        }
    }

    pub(crate) fn time<T>(&self, f: impl FnOnce() -> T) -> T {
        let started = crate::platform::Instant::now();
        let out = f();
        self.count.fetch_add(1, Relaxed);
        self.nanos
            .fetch_add(started.elapsed().as_nanos() as u64, Relaxed);
        out
    }

    fn snapshot(&self) -> Timing {
        Timing {
            count: self.count.load(Relaxed),
            total: Duration::from_nanos(self.nanos.load(Relaxed)),
        }
    }
}

pub(crate) static ZONE_MAP_CHECKED: AtomicU64 = AtomicU64::new(0);
pub(crate) static ZONE_MAP_PRUNED: AtomicU64 = AtomicU64::new(0);
pub(crate) static DOC_CACHE_HITS: AtomicU64 = AtomicU64::new(0);
pub(crate) static DOC_CACHE_MISSES: AtomicU64 = AtomicU64::new(0);
pub(crate) static FSYNC: Timer = Timer::new();
pub(crate) static WAL_COMMIT: Timer = Timer::new();

#[derive(Debug, Clone, Copy, Default)]
pub struct Timing {
    pub count: u64,
    pub total: Duration,
}

/// Totals since the process started.
#[derive(Debug, Clone, Copy, Default)]
pub struct Snapshot {
    /// Documents a scan tested against their zone maps.
    pub zone_map_checked: u64,
    /// Of those, documents skipped without being read.
    pub zone_map_pruned: u64,
    pub doc_cache_hits: u64,
    pub doc_cache_misses: u64,
    pub fsync: Timing,
    /// Writing and syncing the commit record of the write-ahead log.
    pub wal_commit: Timing,
}

pub fn snapshot() -> Snapshot {
    Snapshot {
        zone_map_checked: ZONE_MAP_CHECKED.load(Relaxed),
        zone_map_pruned: ZONE_MAP_PRUNED.load(Relaxed),
        doc_cache_hits: DOC_CACHE_HITS.load(Relaxed),
        doc_cache_misses: DOC_CACHE_MISSES.load(Relaxed),
        fsync: FSYNC.snapshot(),
        wal_commit: WAL_COMMIT.snapshot(),
    }
}
