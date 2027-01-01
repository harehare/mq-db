//! Deadline, cancellation and intermediate-row cap for one statement.

use super::cancel::{
    CancelScope, cancelled, committed, current_flag, seen_cancelled, set_committed,
};
use super::output::QueryOutput;
use super::value::Value;
use crate::MqdbError;
use crate::error::TIME_LIMIT_EXCEEDED;
use crate::platform::Instant;
use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// Bounds on the work a statement may do; the default is unbounded.
#[derive(Debug, Clone, Copy, Default)]
pub struct QueryLimits {
    /// Evaluation stops with an error once this has passed.
    pub deadline: Option<Instant>,
    /// Most rows a join, `UNNEST` or recursive CTE may produce.
    pub max_intermediate_rows: Option<usize>,
    /// Most bytes of text a statement may build and hold at once, and its result
    /// may contain. Text that is only read from the store counts in the result.
    pub max_result_bytes: Option<usize>,
}

/// How many `stop()` calls share one clock read.
const CLOCK_INTERVAL: u32 = 256;
/// How many `stop()` calls share one look at the cancel flag.
const CANCEL_INTERVAL: u32 = 64;

thread_local! {
    static LIMITS: Cell<QueryLimits> = Cell::new(QueryLimits::default());
    static TICKS: Cell<u32> = const { Cell::new(0) };
    // Sticky, so a loop that stopped early can never pass off its partial result.
    static EXPIRED: Cell<bool> = const { Cell::new(false) };
    /// Bytes of text the statement has built and holds.
    static HELD: Cell<usize> = const { Cell::new(0) };
}

pub(super) struct LimitScope(QueryLimits, bool, usize);

impl LimitScope {
    pub(super) fn enter(limits: QueryLimits) -> Self {
        let scope = Self(
            LIMITS.replace(limits),
            EXPIRED.replace(false),
            HELD.replace(0),
        );
        TICKS.set(0);
        scope
    }
}

impl Drop for LimitScope {
    fn drop(&mut self) {
        LIMITS.set(self.0);
        EXPIRED.set(self.1);
        HELD.set(self.2);
    }
}

/// What bounds the running statement, to carry to the threads working for it.
#[derive(Clone)]
pub(super) struct StatementBounds {
    limits: QueryLimits,
    cancel: Option<Arc<AtomicBool>>,
}

impl StatementBounds {
    pub(super) fn current() -> Self {
        Self {
            limits: LIMITS.get(),
            cancel: current_flag(),
        }
    }

    /// Applies them to this thread until the scopes are dropped.
    pub(super) fn enter(&self) -> (LimitScope, Option<CancelScope>) {
        (
            LimitScope::enter(self.limits),
            self.cancel.clone().map(CancelScope::enter),
        )
    }
}

/// The error for work that a thread gave up.
pub(super) fn stopped() -> MqdbError {
    // Without one, the flag was lowered again after the thread had seen it.
    check()
        .err()
        .unwrap_or_else(|| MqdbError::SqlExec("query cancelled".into()))
}

fn expired_now() -> bool {
    let expired = EXPIRED.get() || LIMITS.get().deadline.is_some_and(|d| Instant::now() >= d);
    EXPIRED.set(expired);
    expired
}

/// For row loops: whether to give up. The caller must then reach [`check`].
pub(crate) fn stop() -> bool {
    let ticks = TICKS.get().wrapping_add(1);
    TICKS.set(ticks);

    if committed() {
        return false;
    }

    if seen_cancelled() || holds_too_much() {
        return true;
    }

    // The first call looks too, so a loop started after a cancel does no work.
    if (ticks == 1 || ticks.is_multiple_of(CANCEL_INTERVAL)) && cancelled() {
        return true;
    }

    if ticks.is_multiple_of(CLOCK_INTERVAL) {
        expired_now()
    } else {
        EXPIRED.get()
    }
}

pub(crate) fn check() -> Result<(), MqdbError> {
    if committed() {
        return Ok(());
    }

    if cancelled() {
        return Err(MqdbError::SqlExec("query cancelled".into()));
    }

    if expired_now() {
        return Err(MqdbError::SqlExec(TIME_LIMIT_EXCEEDED.into()));
    }

    if holds_too_much() {
        return Err(too_much_text());
    }

    Ok(())
}

fn holds_too_much() -> bool {
    exceeds_bytes(HELD.get())
}

fn exceeds_bytes(bytes: usize) -> bool {
    LIMITS.get().max_result_bytes.is_some_and(|max| bytes > max)
}

fn too_much_text() -> MqdbError {
    let max = LIMITS.get().max_result_bytes.unwrap_or_default();

    MqdbError::SqlExec(format!(
        "query exceeded the limit of {max} bytes of text; select fewer or shorter values"
    ))
}

/// Counts `bytes` of text that the statement goes on holding. The caller must then
/// reach [`stop`] or [`check`].
pub(super) fn hold(bytes: usize) {
    HELD.set(HELD.get().saturating_add(bytes));
}

/// The bytes only `v` holds: a value read from the store shares its text.
pub(super) fn built_len(v: &Value) -> usize {
    match v {
        Value::Str(s) if Arc::strong_count(s) == 1 => s.len(),
        _ => 0,
    }
}

/// [`hold`] for the text of values just evaluated.
pub(super) fn hold_built<'v>(values: impl IntoIterator<Item = &'v Value>) {
    hold(values.into_iter().map(built_len).sum());
}

/// Runs `query`, after which only its result is still held.
pub(super) fn holding_only_result<E>(
    query: impl FnOnce() -> Result<QueryOutput, E>,
) -> Result<QueryOutput, E> {
    let before = HELD.get();
    let out = query()?;

    if HELD.get() > before && !holds_too_much() {
        HELD.set(before);
        hold_built(out.rows.iter().flatten());
    }

    Ok(out)
}

/// Runs `query`, whose result is dropped or bounded by the caller.
pub(super) fn holding_nothing<T>(query: impl FnOnce() -> T) -> T {
    let before = HELD.get();
    let out = query();

    if !holds_too_much() {
        HELD.set(before);
    }

    out
}

/// The bytes of text in `out`, shared or not.
pub(super) fn result_bytes(out: &QueryOutput) -> usize {
    let texts = out.rows.iter().flatten().filter_map(Value::as_str);

    texts.fold(0, |sum, s| sum.saturating_add(s.len()))
}

/// Errors if `out` is too large to answer with.
pub(super) fn check_result(out: QueryOutput) -> Result<QueryOutput, MqdbError> {
    check()?;

    if LIMITS.get().max_result_bytes.is_some() && exceeds_bytes(result_bytes(&out)) {
        return Err(too_much_text());
    }

    Ok(out)
}

/// Call right before applying a change: the last chance to abort it. After this
/// the statement runs to the end, so it is never half applied.
pub(crate) fn commit_point() -> Result<(), MqdbError> {
    check()?;
    set_committed();
    Ok(())
}

/// Errors if a join or CTE would hold `rows` rows.
pub(super) fn check_rows(rows: usize) -> Result<(), MqdbError> {
    match LIMITS.get().max_intermediate_rows {
        Some(max) if rows > max => Err(MqdbError::SqlExec(format!(
            "query exceeded the limit of {max} intermediate rows; narrow the join or CTE"
        ))),
        _ => Ok(()),
    }
}

/// The longest string, in bytes, a function or `||` builds; longer is `NULL`, so
/// that one query cannot exhaust the memory of a server.
pub(super) const MAX_BUILT_LEN: usize = 10_000_000;

/// `parts` joined by `sep`, or `None` past [`MAX_BUILT_LEN`].
pub(super) fn join_within_limit(
    parts: impl IntoIterator<Item = String>,
    sep: &str,
) -> Option<String> {
    let mut out = String::new();

    for (i, part) in parts.into_iter().enumerate() {
        let sep = if i == 0 { "" } else { sep };

        if out.len() + sep.len() + part.len() > MAX_BUILT_LEN {
            return None;
        }

        out.push_str(sep);
        out.push_str(&part);
    }

    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    #[test]
    fn an_observed_cancel_stays_observed() {
        let flag = Arc::new(AtomicBool::new(false));
        let scope = CancelScope::enter(Arc::clone(&flag));
        assert!(!stop());

        flag.store(true, Ordering::Relaxed);
        assert!((0..CANCEL_INTERVAL).any(|_| stop()));
        assert!((0..CANCEL_INTERVAL * 2).all(|_| stop()));

        drop(scope);
        assert!(!stop());
    }
}
