//! Unrelated changes made durable by one commit.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use super::{ParsedStatement, QueryLimits, QueryOutput, SqlEngine};
use crate::{DocumentStore, MqdbError};

/// A change for [`DocumentStore::execute_group`], with bounds of its own.
#[derive(Debug, Clone)]
pub struct GroupedChange {
    pub statement: ParsedStatement,
    pub limits: QueryLimits,
    /// The change is given up once this becomes true.
    pub cancel: Arc<AtomicBool>,
}

impl GroupedChange {
    fn run(&self, store: &DocumentStore, session: u64) -> Result<QueryOutput, MqdbError> {
        SqlEngine::with_session(store, session)?
            .deny_files()
            .with_limits(self.limits)
            .cancel_on(Arc::clone(&self.cancel))
            .execute_parsed(&self.statement)
    }
}

/// `e` once more, for another change that the same commit held.
fn repeated(e: &MqdbError) -> MqdbError {
    match e {
        MqdbError::CommitUncertain(why) => MqdbError::CommitUncertain(why.clone()),
        MqdbError::Io(e) => MqdbError::Io(std::io::Error::new(e.kind(), e.to_string())),
        MqdbError::ReopenRequired => MqdbError::ReopenRequired,
        other => MqdbError::Storage(other.to_string()),
    }
}

impl DocumentStore {
    /// Runs the changes that `next` gives, in order, until it gives none, and commits
    /// them together: disks take about as long to sync one change as many. Each has
    /// the outcome it would have alone, so one that fails leaves the others in place.
    /// None is visible to other sessions before all are durable; a commit that fails
    /// fails every change in it. Results are in the order given.
    ///
    /// Meant for remote SQL, so file access is refused, as is anything that a
    /// transaction may not hold (see [`ParsedStatement::can_roll_back`]).
    pub fn execute_group(
        &self,
        mut next: impl FnMut() -> Option<GroupedChange>,
    ) -> Vec<Result<QueryOutput, MqdbError>> {
        let Some(first) = next() else {
            return Vec::new();
        };
        let Some(second) = next() else {
            return vec![self.run_alone(&first)];
        };
        let session = Self::new_session_id();
        let alive = Arc::new(());
        let mut changes = vec![first, second];

        if self.begin_table_transaction(session, Some(&alive)).is_err() {
            changes.extend(std::iter::from_fn(next));
            return changes.iter().map(|c| self.run_alone(c)).collect();
        }

        let mut results = Vec::new();

        loop {
            for change in &changes[results.len()..] {
                results.push(match change.statement.can_roll_back() {
                    true => change.run(self, session),
                    false => Err(not_allowed()),
                });
            }

            match next() {
                Some(change) => changes.push(change),
                None => break,
            }
        }

        let Err(failed) = self.commit_transaction(session) else {
            return results;
        };

        // An uncertain commit has already closed the transaction.
        if !matches!(failed, MqdbError::CommitUncertain(_)) {
            let _ = self.rollback_transaction_tables_only(session);
        }

        if !self.needs_reopen() {
            // Nothing was written, perhaps because of one change only.
            return changes.iter().map(|c| self.run_alone(c)).collect();
        }

        results
            .into_iter()
            .map(|result| result.and_then(|_| Err(repeated(&failed))))
            .collect()
    }

    fn run_alone(&self, change: &GroupedChange) -> Result<QueryOutput, MqdbError> {
        if !change.statement.can_roll_back() {
            return Err(not_allowed());
        }

        change.run(self, Self::new_session_id())
    }
}

fn not_allowed() -> MqdbError {
    MqdbError::SqlExec("not allowed in a group of changes".into())
}
