use thiserror::Error;

pub(crate) const TIME_LIMIT_EXCEEDED: &str = "query exceeded its time limit";

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum MqdbError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Parse error: {0}")]
    Parse(String),

    #[error("Storage error: {0}")]
    Storage(String),

    /// The commit failed after it may have become durable; reopening the store
    /// settles whether it applied.
    #[error("commit outcome unknown, reopen the store: {0}")]
    CommitUncertain(String),

    /// Refused because an earlier commit failed midway: memory may no
    /// longer match the file.
    #[error("an earlier commit failed with an unknown outcome or lost pages; reopen the store")]
    ReopenRequired,

    /// Another session's transaction is open. Nothing was changed; retry once it
    /// has ended.
    #[error("the store is busy: another session has a transaction open")]
    Busy,

    /// A change to a [`ReadOnlyStore`](crate::ReadOnlyStore).
    #[error("the store was opened read-only; use `DocumentStore::open` to change it")]
    ReadOnly,

    /// Another process or store has the file open for writing. See
    /// [`OpenOptions::busy_timeout`](crate::OpenOptions::busy_timeout) to wait.
    #[error("database is already open for writing (lock: {}): {source}", path.display())]
    Locked {
        path: std::path::PathBuf,
        source: std::io::Error,
    },

    /// A `NOT NULL`, `UNIQUE` or `PRIMARY KEY` constraint refused a change.
    #[error("SQL execution error: {0}")]
    Constraint(String),

    /// A statement given [`expect_rows`](crate::sql::ParsedStatement::expect_rows)
    /// changed or returned another number of rows.
    #[error("expected {expected} row(s), got {actual}")]
    UnexpectedRows { expected: usize, actual: usize },

    #[error("Document not found: id={0}")]
    DocumentNotFound(u32),

    #[error("SQL parse error: {0}")]
    SqlParse(String),

    #[error("SQL execution error: {0}")]
    SqlExec(String),

    #[error("mq error: {0}")]
    Mq(String),

    #[error("embedding error: {0}")]
    Embed(String),
}

impl MqdbError {
    /// Whether a statement was aborted by [`QueryLimits::deadline`](crate::QueryLimits).
    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::SqlExec(m) if m == TIME_LIMIT_EXCEEDED)
    }
}
