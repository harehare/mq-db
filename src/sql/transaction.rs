//! Several statements applied as one.

use std::sync::Arc;

use super::cancel::CancelScope;
use super::limits::{self, LimitScope};
use super::{ParsedStatement, QueryOutput, SqlEngine};
use crate::MqdbError;

/// Why [`SqlEngine::execute_transaction`] applied nothing.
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

impl std::error::Error for TransactionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

impl SqlEngine<'_> {
    /// Runs `statements` in order and publishes their changes together, or none
    /// of them. `BEGIN` and the like, `ATTACH`, `DETACH`, `COPY`, `PRAGMA` and
    /// writes to Markdown files are refused.
    ///
    /// Others sharing the store can read changes before they are committed, so
    /// hold it exclusively if that matters.
    pub fn execute_transaction(
        &self,
        statements: &[ParsedStatement],
    ) -> Result<Vec<QueryOutput>, TransactionError> {
        let at = |statement, error| TransactionError { statement, error };
        if let Some(i) = statements.iter().position(|s| !s.can_roll_back()) {
            let error = MqdbError::SqlExec("not allowed in a transaction".into());
            return Err(at(Some(i), error));
        }
        self.store
            .begin_table_transaction(self.session_id)
            .map_err(|e| at(None, e))?;
        let applied = statements
            .iter()
            .enumerate()
            .map(|(i, s)| self.execute_parsed(s).map_err(|e| at(Some(i), e)))
            .collect::<Result<Vec<_>, _>>()
            .and_then(|out| {
                self.commit_in_time().map_err(|e| at(None, e))?;
                Ok(out)
            });
        if applied.is_err() {
            let _ = self.store.rollback_transaction_tables_only();
        }
        applied
    }

    fn commit_in_time(&self) -> Result<(), MqdbError> {
        let _limit_scope = self.limits.map(LimitScope::enter);
        let _cancel_scope = self
            .cancel
            .as_ref()
            .map(|f| CancelScope::enter(Arc::clone(f)));
        limits::check()?;
        self.store.commit_transaction()
    }
}
