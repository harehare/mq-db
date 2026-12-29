use std::{
    path::Path,
    time::{Duration, Instant},
};

use crate::{DocumentStore, MqdbError};

const LOCK_POLL: Duration = Duration::from_millis(20);

/// How to open a store file for writing.
///
/// ```no_run
/// # use std::time::Duration;
/// let store = mq_db::OpenOptions::new()
///     .busy_timeout(Duration::from_secs(5))
///     .open("store.mq-db")?;
/// # Ok::<(), mq_db::MqdbError>(())
/// ```
#[derive(Debug, Clone, Default)]
pub struct OpenOptions {
    busy_timeout: Duration,
}

impl OpenOptions {
    pub fn new() -> Self {
        Self::default()
    }

    /// How long to wait for the file's writer lock, and then for another session's
    /// transaction (see [`DocumentStore::set_busy_timeout`]). Zero, the default,
    /// does not wait.
    pub fn busy_timeout(mut self, timeout: Duration) -> Self {
        self.busy_timeout = timeout;
        self
    }

    /// [`DocumentStore::open`] with these options.
    pub fn open(&self, path: impl AsRef<Path>) -> Result<DocumentStore, MqdbError> {
        self.retry(|| DocumentStore::open(path.as_ref()))
    }

    /// [`DocumentStore::open_deferred`] with these options.
    pub fn open_deferred(&self, path: impl AsRef<Path>) -> Result<DocumentStore, MqdbError> {
        self.retry(|| DocumentStore::open_deferred(path.as_ref()))
    }

    fn retry(
        &self,
        open: impl Fn() -> Result<DocumentStore, MqdbError>,
    ) -> Result<DocumentStore, MqdbError> {
        let start = Instant::now();

        loop {
            match open() {
                Err(MqdbError::Locked { .. }) if start.elapsed() < self.busy_timeout => {
                    std::thread::sleep(LOCK_POLL);
                }
                result => {
                    return result.map(|mut store| {
                        store.set_busy_timeout(self.busy_timeout);
                        store
                    });
                }
            }
        }
    }
}
