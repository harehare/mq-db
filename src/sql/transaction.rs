//! Several statements applied as one.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use super::cancel::CancelScope;
use super::limits::{self, LimitScope, QueryLimits};
use super::{ParsedStatement, QueryOutput, SqlEngine, StatementClass};
use crate::{DocumentStore, MqdbError};

/// Why [`DocumentStore::execute_transaction`] failed. Nothing was applied,
/// unless `error` is [`MqdbError::CommitUncertain`].
#[derive(Debug)]
pub struct TransactionError {
    /// Position of the statement that failed or was refused, or `None` if
    /// beginning or committing failed.
    pub statement: Option<usize>,
    pub error: MqdbError,
}

impl std::fmt::Display for TransactionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.statement {
            Some(i) => write!(f, "statement {}: {}", i + 1, self.error),
            None => self.error.fmt(f),
        }
    }
}

impl From<MqdbError> for TransactionError {
    /// A failure of no statement in particular.
    fn from(error: MqdbError) -> Self {
        Self {
            statement: None,
            error,
        }
    }
}

impl std::error::Error for TransactionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

impl DocumentStore {
    /// Runs `statements` in order and publishes their changes together, or none
    /// of them. If none changes anything, they read one version without keeping
    /// other sessions from writing. `BEGIN` and the like, `ATTACH`, `DETACH`, `COPY`, `PRAGMA` and
    /// writes to Markdown files are refused.
    ///
    /// Parse with [`ParsedStatement::parse_single`] so no statement is dropped.
    pub fn execute_transaction(
        &mut self,
        statements: &[ParsedStatement],
    ) -> Result<Vec<QueryOutput>, TransactionError> {
        self.transact(statements, false)
    }

    fn transact(
        &mut self,
        statements: &[ParsedStatement],
        deny_files: bool,
    ) -> Result<Vec<QueryOutput>, TransactionError> {
        let at = |statement, error| TransactionError { statement, error };

        let mut engine = SqlEngine::new(self).map_err(|e| at(None, e))?;

        if deny_files {
            engine = engine.deny_files();
        }

        let out = engine.execute_transaction(statements)?;
        // Already committed; a failed compaction isn't an error.
        if let Err(e) = self.auto_vacuum() {
            eprintln!("mq-db: auto-vacuum failed: {e}");
        }

        Ok(out)
    }

    /// [`execute_transaction`](Self::execute_transaction), aborted once `limits`
    /// are exceeded or `cancel` becomes true. Meant for remote SQL, so file
    /// access is refused, including through stored views.
    pub fn execute_transaction_bounded(
        &mut self,
        statements: &[ParsedStatement],
        limits: QueryLimits,
        cancel: Arc<AtomicBool>,
    ) -> Result<Vec<QueryOutput>, TransactionError> {
        let _limit_scope = LimitScope::enter(limits);
        let _cancel_scope = CancelScope::enter(cancel);
        self.transact(statements, true)
    }
}

impl SqlEngine<'_> {
    /// [`DocumentStore::execute_transaction`] under this engine's limits, without
    /// the auto-vacuum, so other sessions can read meanwhile.
    pub fn execute_transaction(
        &self,
        statements: &[ParsedStatement],
    ) -> Result<Vec<QueryOutput>, TransactionError> {
        let at = |statement, error| TransactionError { statement, error };

        if let Some(i) = statements.iter().position(|s| !s.can_roll_back()) {
            let error = MqdbError::SqlExec("not allowed in a transaction".into());
            return Err(at(Some(i), error));
        }

        let _limit_scope = self.limits.map(LimitScope::enter);
        let _cancel_scope = self
            .cancel
            .as_ref()
            .map(|f| CancelScope::enter(Arc::clone(f)));
        let alive = self.alive.as_ref();

        if statements.iter().all(|s| s.class() == StatementClass::Read) {
            self.store.begin_read_transaction(self.session_id, alive)
        } else {
            self.store.begin_transaction(self.session_id, alive)
        }
        .map_err(|e| at(None, e))?;
        let applied = statements
            .iter()
            .enumerate()
            .map(|(i, s)| {
                self.execute_parsed(s)
                    .and_then(|out| {
                        s.check_expected_rows(&out)?;
                        // All the results are held until the end.
                        limits::hold(limits::result_bytes(&out));
                        limits::check()?;
                        Ok(out)
                    })
                    .map_err(|e| at(Some(i), e))
            })
            .collect::<Result<Vec<_>, _>>()
            .and_then(|out| {
                limits::check()
                    .and_then(|()| self.store.commit_transaction(self.session_id))
                    .map_err(|e| at(None, e))?;
                Ok(out)
            });
        applied.map_err(|mut failed| {
            // An uncertain commit has already closed the transaction.
            if !matches!(failed.error, MqdbError::CommitUncertain(_))
                && let Err(e) = self.store.rollback_transaction_tables_only(self.session_id)
            {
                failed.error =
                    MqdbError::SqlExec(format!("{}; rollback failed: {e}", failed.error));
            }
            failed
        })
    }
}
