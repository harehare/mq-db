//! Row-level join helpers.

use super::compiled::CompiledExpr;
use super::output::QueryOutput;
use super::rows::qualify_row;
use super::value::{JoinKey, Row, Value, value_join_key};
use rustc_hash::FxHashMap;
use sqlparser::ast::Expr;
use std::cell::RefCell;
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

pub(super) fn cross_join(left: Vec<Row>, right: Vec<Row>) -> Vec<Row> {
    let mut out = Vec::with_capacity(left.len() * right.len());
    for l in &left {
        for r in &right {
            out.push(combine_rows(l, r));
        }
    }
    out
}

/// Equi-join fast path: hashes `right` by `right_key_expr` and probes it with
/// `left_key_expr` per left row instead of the full `left * right` cross
/// product. `full_predicate` is still checked per candidate pair, so results
/// match `cross_join` + `.retain(full_predicate)` exactly. When `outer` is
/// set (a `LEFT JOIN`), a left row with no matching (or no truthy-predicate)
/// right row is still emitted once, NULL-extended over `right_cols`.
pub(super) fn hash_equi_join(
    left: Vec<Row>,
    right: Vec<Row>,
    left_key_expr: &Expr,
    right_key_expr: &Expr,
    full_predicate: &Expr,
    outer: bool,
    right_cols: &[String],
) -> Vec<Row> {
    let (Some(first_l), Some(first_r)) = (left.first(), right.first()) else {
        return if outer && let Some(l) = left.first() {
            let ext = null_extended_columns(l, right_cols);
            left.iter().map(|l| null_extend_row(l, &ext)).collect()
        } else {
            Vec::new()
        };
    };
    let left_key = CompiledExpr::new(left_key_expr, &first_l.columns);
    let right_key = CompiledExpr::new(right_key_expr, &first_r.columns);
    let predicate = CompiledExpr::new(
        full_predicate,
        &combined_columns(&first_l.columns, &first_r.columns),
    );

    let mut buckets: FxHashMap<JoinKey, Vec<usize>> = FxHashMap::default();
    for (i, r) in right.iter().enumerate() {
        if let Some(key) = value_join_key(&right_key.eval(r)) {
            buckets.entry(key).or_default().push(i);
        }
    }

    let ext = null_extended_columns(first_l, right_cols);
    let mut scratch = Row {
        columns: combined_columns(&first_l.columns, &first_r.columns),
        values: Vec::new(),
    };
    let mut out = Vec::new();
    for l in &left {
        let mut matched = false;
        if let Some(key) = value_join_key(&left_key.eval(l))
            && let Some(candidates) = buckets.get(&key)
        {
            for &i in candidates {
                combine_into(&mut scratch, l, &right[i]);
                if predicate.is_truthy(&scratch) {
                    matched = true;
                    out.push(scratch.clone());
                }
            }
        }
        if outer && !matched {
            out.push(null_extend_row(l, &ext));
        }
    }
    out
}
