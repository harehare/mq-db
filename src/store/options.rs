use std::{
    path::Path,
    time::{Duration, Instant},
};

use crate::{DocumentStore, MqdbError, storage::sleep_before};

/// The wait between attempts doubles from the first to the second, so that short
/// timeouts get several attempts.
const FIRST_POLL: Duration = Duration::from_millis(1);
const LONGEST_POLL: Duration = Duration::from_millis(20);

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
        self.retry(|deadline| DocumentStore::open_within(path.as_ref(), deadline))
    }

    /// [`DocumentStore::open_deferred`] with these options.
    pub fn open_deferred(&self, path: impl AsRef<Path>) -> Result<DocumentStore, MqdbError> {
        self.retry(|deadline| DocumentStore::open_deferred_within(path.as_ref(), deadline))
    }

    fn retry(
        &self,
        open: impl Fn(Option<Instant>) -> Result<DocumentStore, MqdbError>,
    ) -> Result<DocumentStore, MqdbError> {
        // `None` if too far away to represent, which waits for ever.
        let deadline = Instant::now().checked_add(self.busy_timeout);
        let mut poll = FIRST_POLL;

        loop {
            match open(deadline) {
                Err(e @ MqdbError::Locked { .. }) => {
                    if !sleep_before(deadline, poll) {
                        return Err(e);
                    }

                    poll = (poll * 2).min(LONGEST_POLL);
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
