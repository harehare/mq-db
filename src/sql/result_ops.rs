//! `ORDER BY`, `LIMIT`/`OFFSET` and set operations on result rows.

use super::compiled::CompiledExpr;
use super::expr::eval_expr;
use super::output::QueryOutput;
use super::value::{Row, Value, ValueKey, row_key};
use crate::MqdbError;
use rustc_hash::{FxHashMap, FxHashSet};
use sqlparser::ast::{
    Expr, LimitClause, OrderByExpr, OrderBySort, Query, SetOperator, SetQuantifier,
};
use std::sync::Arc;

pub(super) fn expr_structurally_eq(a: &Expr, b: &Expr) -> bool {
    a == b
}

/// Sorts `rows` by `exprs` (stable), keeping only the first `keep` rows when given.
pub(super) fn apply_order_by_exprs(
    rows: &mut Vec<Row>,
    exprs: &[OrderByExpr],
    keep: Option<usize>,
) {
    let Some(first) = rows.first() else {
        return;
    };
    let columns = Arc::clone(&first.columns);
    let compiled: Vec<CompiledExpr> = exprs
        .iter()
        .map(|ob| CompiledExpr::new(&ob.expr, &columns))
        .collect();
    let desc: Vec<bool> = exprs
        .iter()
        .map(|ob| ob.options.sort == Some(OrderBySort::Desc))
        .collect();
    let n = exprs.len();
    let keys: Vec<Value> = rows
        .iter()
        .flat_map(|row| compiled.iter().map(|c| c.eval(row)))
        .collect();
    let cmp = |&a: &usize, &b: &usize| {
        for (i, &d) in desc.iter().enumerate() {
            let ord = keys[a * n + i].sort_cmp(&keys[b * n + i]);
            let ord = if d { ord.reverse() } else { ord };
            if ord.is_ne() {
                return ord;
            }
        }
        a.cmp(&b)
    };
    let mut order: Vec<usize> = (0..rows.len()).collect();
    match keep {
        Some(0) => order.clear(),
        Some(k) if k < order.len() => {
            order.select_nth_unstable_by(k - 1, cmp);
            order.truncate(k);
            order.sort_unstable_by(cmp);
        }
        _ => order.sort_unstable_by(cmp),
    }
    let mut taken: Vec<Option<Row>> = std::mem::take(rows).into_iter().map(Some).collect();
    *rows = order.into_iter().filter_map(|i| taken[i].take()).collect();
}

/// Streaming `ORDER BY ... LIMIT k`: keeps the `k` best rows (ties by arrival
/// order, like a stable sort) and clones a row only if it can still make it.
pub(super) struct TopK<'e> {
    compiled: Vec<CompiledExpr<'e>>,
    desc: Vec<bool>,
    k: usize,
    seq: usize,
    buf: Vec<(Vec<Value>, usize, Row)>,
    worst: Option<Vec<Value>>,
}

impl<'e> TopK<'e> {
    pub(super) fn new(exprs: &'e [OrderByExpr], columns: &Arc<[String]>, k: usize) -> Self {
        Self {
            compiled: exprs
                .iter()
                .map(|ob| CompiledExpr::new(&ob.expr, columns))
                .collect(),
            desc: exprs
                .iter()
                .map(|ob| ob.options.sort == Some(OrderBySort::Desc))
                .collect(),
            k,
            seq: 0,
            buf: Vec::new(),
            worst: None,
        }
    }

    fn cmp_keys(&self, a: &[Value], b: &[Value]) -> std::cmp::Ordering {
        for (i, &d) in self.desc.iter().enumerate() {
            let ord = a[i].sort_cmp(&b[i]);
            let ord = if d { ord.reverse() } else { ord };
            if ord.is_ne() {
                return ord;
            }
        }
        std::cmp::Ordering::Equal
    }

    pub(super) fn offer(&mut self, row: &Row) {
        let keys: Vec<Value> = self.compiled.iter().map(|c| c.eval(row)).collect();
        self.seq += 1;
        // Later arrivals lose ties, so equal-to-worst is out too.
        if let Some(w) = &self.worst
            && self.cmp_keys(&keys, w).is_ge()
        {
            return;
        }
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

/// The `(offset, limit)` row counts of literal `OFFSET`/`LIMIT` expressions.
pub(super) fn limit_offset_counts(
    limit: Option<&Expr>,
    offset: Option<&Expr>,
) -> (usize, Option<usize>) {
    let dummy = Row {
        columns: vec![].into(),
        values: vec![],
    };
    let count = |e: &Expr| match eval_expr(e, &dummy) {
        Value::Int(n) => Some(n as usize),
        _ => None,
    };
    (offset.and_then(count).unwrap_or(0), limit.and_then(count))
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
