//! Row-level join helpers.

use super::compiled::CompiledExpr;
use super::limits;
use super::output::QueryOutput;
use super::rows::qualify_row;
use super::value::{JoinKey, Row, Value, value_join_key};
use crate::MqdbError;
use rustc_hash::FxHashMap;
use sqlparser::ast::Expr;
use std::cell::RefCell;
use std::ops::ControlFlow;
use std::sync::Arc;

pub(super) fn parse_display_value(s: &str) -> Value {
    if let Ok(n) = s.parse::<i64>() {
        Value::Int(n)
    } else if let Ok(f) = s.parse::<f64>() {
        Value::Float(f)
    } else {
        Value::str(s.to_string())
    }
}

pub(super) fn output_to_rows(out: &QueryOutput, prefix: &str) -> Vec<Row> {
    let columns: Arc<[String]> = out.columns.clone().into();
    out.rows
        .iter()
        .map(|r| {
            qualify_row(
                Row {
                    columns: Arc::clone(&columns),
                    values: r.clone(),
                },
                prefix,
            )
        })
        .collect()
}

/// [`output_to_rows`] for an output nobody else holds: moves the cells.
pub(super) fn into_rows(out: QueryOutput, prefix: &str) -> Vec<Row> {
    let columns: Arc<[String]> = out.columns.into();
    out.rows
        .into_iter()
        .map(|values| {
            qualify_row(
                Row {
                    columns: Arc::clone(&columns),
                    values,
                },
                prefix,
            )
        })
        .collect()
}

type Columns = Arc<[String]>;

thread_local! {
    /// Last `(left, right, combined)` column sets. Join loops combine the same
    /// pair of column sets for every row, so this saves rebuilding the names.
    /// It owns the `Arc`s, so a cached pointer can never be reused by a
    /// different allocation.
    static LAST_COMBINED: RefCell<Option<(Columns, Columns, Columns)>> = const { RefCell::new(None) };
}

pub(super) fn combined_columns(l: &Columns, r: &Columns) -> Columns {
    LAST_COMBINED.with(|cell| {
        if let Some((cl, cr, out)) = cell.borrow().as_ref()
            && Arc::ptr_eq(cl, l)
            && Arc::ptr_eq(cr, r)
        {
            return out.clone();
        }
        let out: Columns = l.iter().chain(r.iter()).cloned().collect();
        *cell.borrow_mut() = Some((l.clone(), r.clone(), out.clone()));
        out
    })
}

pub(super) fn combine_rows(l: &Row, r: &Row) -> Row {
    let mut row = Row {
        columns: combined_columns(&l.columns, &r.columns),
        values: Vec::with_capacity(l.values.len() + r.values.len()),
    };
    combine_into(&mut row, l, r);
    row
}

/// Overwrites `row`'s values with `l`'s then `r`'s, keeping its allocation;
/// `row.columns` must already be the combined set.
pub(super) fn combine_into(row: &mut Row, l: &Row, r: &Row) {
    row.values.clear();
    row.values.extend(l.values.iter().cloned());
    row.values.extend(r.values.iter().cloned());
}

/// The columns of `l` NULL-extended over `right_cols`, built once per join.
pub(super) fn null_extended_columns(l: &Row, right_cols: &[String]) -> Arc<[String]> {
    l.columns.iter().chain(right_cols).cloned().collect()
}

/// Extends a left row with NULLs for every right-hand column, for a `LEFT
/// JOIN` left row that found no matching partner. `columns` is
/// [`null_extended_columns`] for the same join.
pub(super) fn null_extend_row(l: &Row, columns: &Arc<[String]>) -> Row {
    let mut vals = Vec::with_capacity(columns.len());
    vals.extend(l.values.iter().cloned());
    vals.resize(columns.len(), Value::Null);
    Row {
        columns: Arc::clone(columns),
        values: vals,
    }
}

pub(super) fn cross_join(left: Vec<Row>, right: Vec<Row>) -> Result<Vec<Row>, MqdbError> {
    let len = left.len().saturating_mul(right.len());
    limits::check_rows(len)?;
    let mut out = Vec::new();
    out.try_reserve_exact(len)
        .map_err(|_| MqdbError::SqlExec(format!("not enough memory to join {len} rows")))?;
    for l in &left {
        for r in &right {
            if limits::stop() {
                limits::check()?;
            }
            out.push(combine_rows(l, r));
        }
    }
    Ok(out)
}

/// The hashed right side of an equi-join, probed one left row at a time.
/// `full_predicate` is checked per candidate pair, so results match
/// `cross_join` + `.retain(full_predicate)` exactly. When `outer` is set (a
/// `LEFT JOIN`), a left row with no match is emitted once, NULL-extended.
pub(super) struct HashProbe<'e> {
    left_key: CompiledExpr<'e>,
    predicate: CompiledExpr<'e>,
    right: Vec<Row>,
    buckets: FxHashMap<JoinKey, Vec<usize>>,
    ext: Arc<[String]>,
    scratch: Row,
    outer: bool,
}

impl<'e> HashProbe<'e> {
    /// `right` must not be empty.
    pub(super) fn new(
        left_cols: &Arc<[String]>,
        right: Vec<Row>,
        left_key_expr: &'e Expr,
        right_key_expr: &'e Expr,
        full_predicate: &'e Expr,
        outer: bool,
    ) -> Self {
        let right_cols = Arc::clone(&right[0].columns);
        let right_key = CompiledExpr::new(right_key_expr, &right_cols);
        let mut buckets: FxHashMap<JoinKey, Vec<usize>> = FxHashMap::default();
        for (i, r) in right.iter().enumerate() {
            if let Some(key) = value_join_key(&right_key.eval(r)) {
                buckets.entry(key).or_default().push(i);
            }
        }
        let columns = combined_columns(left_cols, &right_cols);
        Self {
            left_key: CompiledExpr::new(left_key_expr, left_cols),
            predicate: CompiledExpr::new(full_predicate, &columns),
            ext: left_cols.iter().chain(right_cols.iter()).cloned().collect(),
            right,
            buckets,
            scratch: Row {
                columns,
                values: Vec::new(),
            },
            outer,
        }
    }

    /// The columns of every row [`Self::probe`] emits.
    pub(super) fn columns(&self) -> &Arc<[String]> {
        &self.scratch.columns
    }

    pub(super) fn probe(
        &mut self,
        l: &Row,
        emit: &mut dyn FnMut(&Row) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        let mut matched = false;
        if let Some(key) = value_join_key(&self.left_key.eval(l))
            && let Some(candidates) = self.buckets.get(&key)
        {
            for &i in candidates {
                // The caller reports this through `limits::check`.
                if limits::stop() {
                    return ControlFlow::Break(());
                }
                combine_into(&mut self.scratch, l, &self.right[i]);
                if self.predicate.is_truthy(&self.scratch) {
                    matched = true;
                    emit(&self.scratch)?;
                }
            }
        }
        if self.outer && !matched {
            emit(&null_extend_row(l, &self.ext))?;
        }
        ControlFlow::Continue(())
    }
}

/// Equi-join fast path: hashes `right` and probes it per left row instead of
/// building the full `left * right` cross product.
pub(super) fn hash_equi_join(
    left: Vec<Row>,
    right: Vec<Row>,
    left_key_expr: &Expr,
    right_key_expr: &Expr,
    full_predicate: &Expr,
    outer: bool,
    right_cols: &[String],
) -> Result<Vec<Row>, MqdbError> {
    let Some(first_l) = left.first() else {
        return Ok(Vec::new());
    };
    if right.is_empty() {
        if !outer {
            return Ok(Vec::new());
        }
        let ext = null_extended_columns(first_l, right_cols);
        return Ok(left.iter().map(|l| null_extend_row(l, &ext)).collect());
    }
    let mut probe = HashProbe::new(
        &first_l.columns,
        right,
        left_key_expr,
        right_key_expr,
        full_predicate,
        outer,
    );
    let mut out = Vec::new();
    for l in &left {
        let mut capped = Ok(());
        let _ = probe.probe(l, &mut |row| {
            out.push(row.clone());
            capped = limits::check_rows(out.len());
            if capped.is_ok() {
                ControlFlow::Continue(())
            } else {
                ControlFlow::Break(())
            }
        });
        capped?;
        if limits::stop() {
            limits::check()?;
        }
    }
    Ok(out)
}
