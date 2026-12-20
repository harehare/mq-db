//! `PRAGMA integrity_check`.

use std::{
    path::Path,
    sync::{Arc, atomic::AtomicBool},
};

use super::cancel::{CancelScope, cancelled};
use super::limits::{self, LimitScope, QueryLimits};
use super::{QueryOutput, Value};
use crate::MqdbError;

/// Runs `PRAGMA integrity_check` on the file at `path`, without a
/// [`DocumentStore`](crate::DocumentStore), so it also works on a store that
/// does not open. Rows are `(severity, message)`.
pub fn integrity_check(
    path: &Path,
    limits: QueryLimits,
    cancel: Arc<AtomicBool>,
) -> Result<QueryOutput, MqdbError> {
    let _limit_scope = LimitScope::enter(limits);
    let _cancel_scope = CancelScope::enter(cancel);
    report_rows(path)
}

pub(super) fn report_rows(path: &Path) -> Result<QueryOutput, MqdbError> {
    let report = crate::backup::check(path);
    limits::check()?;

    if cancelled() {
        return Err(MqdbError::SqlExec("query cancelled".into()));
    }

    let row = |severity: &str, message: String| vec![Value::str(severity), Value::str(message)];
    let mut rows: Vec<_> = report
        .problems
        .into_iter()
        .map(|p| row("error", p))
        .chain(report.warnings.into_iter().map(|w| row("warning", w)))
        .collect();
    if rows.is_empty() {
        rows.push(row("ok", "ok".into()));
    }

    Ok(QueryOutput {
        columns: vec!["severity".into(), "message".into()],
        rows,
    })
}
