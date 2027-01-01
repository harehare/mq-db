//! `ORDER BY`, `LIMIT`/`OFFSET` and set operations on result rows.

use super::analysis::{expr_has_subquery, validate_expr_columns};
use super::column::Columns;
use super::compiled::{CompiledExpr, eval_const};
use super::limits;
use super::output::QueryOutput;
use super::value::{Row, Value, ValueKey, row_key};
use crate::MqdbError;
use rustc_hash::{FxHashMap, FxHashSet};
use sqlparser::ast::{
    Expr, LimitClause, OrderByExpr, OrderBySort, Query, SetOperator, SetQuantifier,
};

/// One `ORDER BY` key's direction and `NULL` placement.
#[derive(Clone, Copy)]
pub(super) struct SortDir {
    desc: bool,
    nulls_first: bool,
}

impl SortDir {
    /// `NULL` is the lowest value unless `NULLS FIRST`/`LAST` says otherwise.
    pub(super) fn new(ob: &OrderByExpr) -> Self {
        let desc = ob.options.sort == Some(OrderBySort::Desc);
        let nulls_first = ob.options.nulls_first.unwrap_or(!desc);
        Self { desc, nulls_first }
    }

    pub(super) fn is_desc(self) -> bool {
        self.desc
    }

    pub(super) fn cmp(self, a: &Value, b: &Value) -> std::cmp::Ordering {
        use std::cmp::Ordering::{Greater, Less};

        match (a, b) {
            (Value::Null, Value::Null) => std::cmp::Ordering::Equal,
            (Value::Null, _) => {
                if self.nulls_first {
                    Less
                } else {
                    Greater
                }
            }
            (_, Value::Null) => {
                if self.nulls_first {
                    Greater
                } else {
                    Less
                }
            }
            _ if self.desc => a.sort_cmp(b).reverse(),
            _ => a.sort_cmp(b),
        }
    }
}

/// What a row is sorted or told apart by.
pub(super) enum RowKey<'e> {
    Expr(CompiledExpr<'e>),
    /// A value the row already holds, at this position.
    Value(usize),
}

impl RowKey<'_> {
    pub(super) fn eval(&self, row: &Row) -> Value {
        match self {
            Self::Expr(e) => e.eval(row),
            Self::Value(i) => row.values.get(*i).cloned().unwrap_or(Value::Null),
        }
    }
}

/// Sorts `rows` by `keys` (stable), keeping only the first `keep` rows when given.
pub(super) fn apply_order_by(
    rows: &mut Vec<Row>,
    keys: &[RowKey],
    dirs: &[SortDir],
    keep: Option<usize>,
) {
    let mut values: Vec<Value> = Vec::with_capacity(rows.len().saturating_mul(keys.len()));

    for row in rows.iter() {
        // The caller then reports why it stopped.
        if limits::stop() {
            return;
        }

        let first = values.len();
        values.extend(keys.iter().map(|k| k.eval(row)));
        limits::hold_built(&values[first..]);
    }

    let order = sorted_order(&values, dirs, rows.len(), keep);
    reorder(rows, order);
}

/// Row indexes in sorted order (stable), from `dirs.len()` keys per row.
pub(super) fn sorted_order(
    keys: &[Value],
    dirs: &[SortDir],
    len: usize,
    keep: Option<usize>,
) -> Vec<usize> {
    let n = dirs.len();
    let cmp = |&a: &usize, &b: &usize| {
        for (i, d) in dirs.iter().enumerate() {
            let ord = d.cmp(&keys[a * n + i], &keys[b * n + i]);

            if ord.is_ne() {
                return ord;
            }
        }

        a.cmp(&b)
    };
    let mut order: Vec<usize> = (0..len).collect();

    match keep {
        Some(0) => order.clear(),
        Some(k) if k < order.len() => {
            order.select_nth_unstable_by(k - 1, cmp);
            order.truncate(k);
            order.sort_unstable_by(cmp);
        }
        _ => order.sort_unstable_by(cmp),
    }

    order
}

/// Rearranges `items` to `order`, dropping the ones it leaves out.
pub(super) fn reorder<T>(items: &mut Vec<T>, order: Vec<usize>) {
    let mut taken: Vec<Option<T>> = std::mem::take(items).into_iter().map(Some).collect();
    *items = order.into_iter().filter_map(|i| taken[i].take()).collect();
}

/// Streaming `ORDER BY ... LIMIT k`: keeps the `k` best rows (ties by arrival
/// order, like a stable sort) and clones a row only if it can still make it.
pub(super) struct TopK<'e> {
    compiled: Vec<CompiledExpr<'e>>,
    dirs: Vec<SortDir>,
    k: usize,
    seq: usize,
    buf: Vec<(Vec<Value>, usize, Row)>,
    worst: Option<Vec<Value>>,
    scratch: Vec<Value>,
}

impl<'e> TopK<'e> {
    pub(super) fn new(exprs: &'e [OrderByExpr], columns: &Columns, k: usize) -> Self {
        Self {
            compiled: exprs
                .iter()
                .map(|ob| CompiledExpr::new(&ob.expr, columns))
                .collect(),
            dirs: exprs.iter().map(SortDir::new).collect(),
            k,
            seq: 0,
            buf: Vec::new(),
            worst: None,
            scratch: Vec::new(),
        }
    }

    fn cmp_keys(&self, a: &[Value], b: &[Value]) -> std::cmp::Ordering {
        for (i, d) in self.dirs.iter().enumerate() {
            let ord = d.cmp(&a[i], &b[i]);

            if ord.is_ne() {
                return ord;
            }
        }

        std::cmp::Ordering::Equal
    }

    pub(super) fn offer(&mut self, row: &Row) {
        let mut keys = std::mem::take(&mut self.scratch);
        keys.clear();
        keys.extend(self.compiled.iter().map(|c| c.eval(row)));
        self.seq += 1;
        // Later arrivals lose ties, so equal-to-worst is out too.
        if let Some(w) = &self.worst
            && self.cmp_keys(&keys, w).is_ge()
        {
            self.scratch = keys;
            return;
        }

        limits::hold_built(&keys);
        self.buf.push((keys, self.seq, row.clone()));

        if self.buf.len() >= (2 * self.k).max(64) {
            self.compact();
        }
    }

    fn order(
        &self,
        a: &(Vec<Value>, usize, Row),
        b: &(Vec<Value>, usize, Row),
    ) -> std::cmp::Ordering {
        self.cmp_keys(&a.0, &b.0).then(a.1.cmp(&b.1))
    }

    fn compact(&mut self) {
        let mut buf = std::mem::take(&mut self.buf);

        if buf.len() > self.k {
            buf.select_nth_unstable_by(self.k - 1, |a, b| self.order(a, b));
            buf.truncate(self.k);
            self.worst = buf
                .iter()
                .max_by(|a, b| self.order(a, b))
                .map(|e| e.0.clone());
        }

        self.buf = buf;
    }

    pub(super) fn finish(mut self) -> Vec<Row> {
        self.compact();
        let mut buf = std::mem::take(&mut self.buf);
        buf.sort_unstable_by(|a, b| self.order(a, b));
        buf.into_iter().map(|e| e.2).collect()
    }
}

fn multiset_counts(rows: &[Vec<Value>]) -> FxHashMap<Vec<ValueKey>, usize> {
    let mut counts = FxHashMap::default();

    for r in rows {
        *counts.entry(row_key(r)).or_insert(0) += 1;
    }

    counts
}

fn key_set(rows: &[Vec<Value>]) -> FxHashSet<Vec<ValueKey>> {
    rows.iter().map(|r| row_key(r)).collect()
}

pub(super) fn dedup_rows(mut rows: Vec<Vec<Value>>) -> Vec<Vec<Value>> {
    let mut seen = FxHashSet::default();
    rows.retain(|r| seen.insert(row_key(r)));
    rows
}

pub(super) fn combine_set_operation(
    left: QueryOutput,
    right: QueryOutput,
    op: &SetOperator,
    quantifier: &SetQuantifier,
) -> Result<QueryOutput, MqdbError> {
    let n_left = left.rows.first().map(|r| r.len());
    let n_right = right.rows.first().map(|r| r.len());
    if let (Some(a), Some(b)) = (n_left, n_right)
        && a != b
    {
        return Err(MqdbError::SqlExec(format!(
            "set operation: left side has {a} column(s), right side has {b}"
        )));
    }
    let columns = if !left.columns.is_empty() {
        left.columns
    } else {
        right.columns
    };
    let all = matches!(quantifier, SetQuantifier::All);
    let rows = match (op, all) {
        (SetOperator::Union, true) => {
            let mut combined = left.rows;
            combined.extend(right.rows);
            combined
        }
        (SetOperator::Union, false) => {
            let mut combined = left.rows;
            combined.extend(right.rows);
            dedup_rows(combined)
        }
        (SetOperator::Intersect, true) => {
            let mut right_counts = multiset_counts(&right.rows);
            left.rows
                .into_iter()
                .filter(|r| match right_counts.get_mut(&row_key(r)) {
                    Some(c) if *c > 0 => {
                        *c -= 1;
                        true
                    }
                    _ => false,
                })
                .collect()
        }
        (SetOperator::Intersect, false) => {
            let right_set = key_set(&right.rows);
            dedup_rows(
                left.rows
                    .into_iter()
                    .filter(|r| right_set.contains(&row_key(r)))
                    .collect(),
            )
        }
        (SetOperator::Except | SetOperator::Minus, true) => {
            let mut right_counts = multiset_counts(&right.rows);
            left.rows
                .into_iter()
                .filter(|r| match right_counts.get_mut(&row_key(r)) {
                    Some(c) if *c > 0 => {
                        *c -= 1;
                        false
                    }
                    _ => true,
                })
                .collect()
        }
        (SetOperator::Except | SetOperator::Minus, false) => {
            let right_set = key_set(&right.rows);
            dedup_rows(
                left.rows
                    .into_iter()
                    .filter(|r| !right_set.contains(&row_key(r)))
                    .collect(),
            )
        }
    };
    Ok(QueryOutput { columns, rows })
}

pub(super) fn apply_limit_offset<T>(
    mut rows: Vec<T>,
    limit: Option<&Expr>,
    offset: Option<&Expr>,
) -> Vec<T> {
    let (skip, take) = limit_offset_counts(limit, offset);
    rows.drain(..skip.min(rows.len()));

    if let Some(take) = take {
        rows.truncate(take);
    }

    rows
}

/// The `(offset, limit)` row counts of literal `OFFSET`/`LIMIT` expressions. A
/// negative one is ignored.
pub(super) fn limit_offset_counts(
    limit: Option<&Expr>,
    offset: Option<&Expr>,
) -> (usize, Option<usize>) {
    let count = |e: &Expr| match eval_const(e) {
        Value::Int(n) => usize::try_from(n).ok(),
        _ => None,
    };
    (offset.and_then(count).unwrap_or(0), limit.and_then(count))
}

/// Rejects a `LIMIT` or `OFFSET` that [`limit_offset_counts`] would ignore: `NULL`
/// and a negative number mean none, anything else must be an integer.
pub(super) fn validate_limit_offset(query: &Query) -> Result<(), MqdbError> {
    for (clause, expr) in [
        ("LIMIT", limit_expr_of(query)),
        ("OFFSET", offset_expr_of(query)),
    ] {
        let Some(expr) = expr else {
            continue;
        };
        validate_expr_columns(&expr, &[])?;

        if expr_has_subquery(&expr) || !matches!(eval_const(&expr), Value::Int(_) | Value::Null) {
            return Err(MqdbError::SqlExec(format!(
                "{clause} must be an integer, got {expr}"
            )));
        }
    }

    Ok(())
}

/// Strips redundant `(...)` wrappers so callers can pattern-match the inner
/// expression directly.
pub(super) fn unwrap_nested(expr: &Expr) -> &Expr {
    match expr {
        Expr::Nested(inner) => unwrap_nested(inner),
        other => other,
    }
}

pub(super) fn limit_expr_of(query: &Query) -> Option<Expr> {
    query.limit_clause.as_ref().and_then(|lc| match lc {
        LimitClause::LimitOffset { limit, .. } => limit.clone(),
        LimitClause::OffsetCommaLimit { limit, .. } => Some(limit.clone()),
    })
}

pub(super) fn offset_expr_of(query: &Query) -> Option<Expr> {
    query.limit_clause.as_ref().and_then(|lc| match lc {
        LimitClause::LimitOffset { offset, .. } => offset.as_ref().map(|o| o.value.clone()),
        LimitClause::OffsetCommaLimit { offset, .. } => Some(offset.clone()),
    })
}
