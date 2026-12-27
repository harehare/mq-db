//! Finding the rows of a custom table by a `UNIQUE` key or an index instead of a scan.

use super::column::Column;
use super::compiled::{column_index, eval_const};
use super::plan::flatten_and_conjuncts;
use super::value::Value;
use crate::store::CustomTableState;
use sqlparser::ast::{BinaryOperator, Expr, InTarget, UnaryOperator};

pub(super) fn is_literal(expr: &Expr) -> bool {
    match expr {
        Expr::Value(_) => true,
        Expr::Nested(e) => is_literal(e),
        Expr::UnaryOp {
            op: UnaryOperator::Minus | UnaryOperator::Plus,
            expr,
        } => matches!(**expr, Expr::Value(_)),
        _ => false,
    }
}

/// The column that `conjunct` limits to some values, and those values.
fn fixed_column(conjunct: &Expr, columns: &[Column]) -> Option<(usize, Vec<Value>)> {
    match conjunct {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Eq,
            right,
        } => {
            let (column, value) = if is_literal(right) {
                (left, right)
            } else {
                (right, left)
            };
            is_literal(value)
                .then(|| column_index(column, columns))?
                .map(|c| (c, vec![eval_const(value)]))
        }
        Expr::In {
            expr,
            target: InTarget::List(list),
            negated: false,
            ..
        } if list.iter().all(is_literal) => Some((
            column_index(expr, columns)?,
            list.iter().map(eval_const).collect(),
        )),
        _ => None,
    }
}

/// Every way to pick one value for each of `columns`; `None` if one of them is not
/// `fixed`, or there are more than `most`.
fn allowed_keys(
    columns: &[usize],
    fixed: &[(usize, Vec<Value>)],
    most: usize,
) -> Option<Vec<Vec<Value>>> {
    let mut keys: Vec<Vec<Value>> = vec![Vec::new()];

    for column in columns {
        // Any conjunct will do for a column, as the rows found are checked again.
        let (_, allowed) = fixed.iter().find(|(c, _)| c == column)?;

        if keys.len().checked_mul(allowed.len())? > most {
            return None;
        }

        keys = keys
            .iter()
            .flat_map(|key| {
                allowed.iter().map(|v| {
                    let mut key = key.clone();
                    key.push(v.clone());
                    key
                })
            })
            .collect();
    }

    Some(keys)
}

#[derive(Clone, Copy)]
enum By {
    /// Position in [`CustomTableState::unique`].
    Unique(usize),
    /// Position in [`CustomTableState::indexes`].
    Index(usize),
}

/// A `UNIQUE` key or an index, of whose columns a `WHERE` allows only some values.
pub(super) struct KeyLookup {
    by: By,
    keys: Vec<Vec<Value>>,
}

impl KeyLookup {
    /// The most selective lookup for `filter`; `None` if it fixes no whole key, or
    /// allows so many rows that a scan is as good.
    pub(super) fn plan(
        state: &CustomTableState,
        columns: &[Column],
        filter: Option<&Expr>,
    ) -> Option<Self> {
        if state.unique.is_empty() && state.indexes.is_empty() {
            return None;
        }

        let fixed: Vec<(usize, Vec<Value>)> = flatten_and_conjuncts(filter?)
            .into_iter()
            .filter_map(|c| fixed_column(c, columns))
            .collect();

        if fixed.is_empty() {
            return None;
        }

        let len = state.rows.len();
        let most = (len / 4).max(1);
        // Each key has one row at most.
        let unique = state.unique.iter().enumerate().filter_map(|(at, group)| {
            let keys = allowed_keys(group, &fixed, most)?;
            Some((keys.len(), By::Unique(at), keys))
        });

        if let Some((_, by, keys)) = unique.min_by_key(|(rows, ..)| *rows) {
            return Some(Self { by, keys });
        }

        state
            .indexes
            .iter()
            .enumerate()
            .filter_map(|(at, index)| {
                let keys = allowed_keys(&index.columns, &fixed, most)?;
                let rows: usize = keys
                    .iter()
                    .map(|key| state.rows.count_indexed(&state.indexes, at, key))
                    .sum();
                Some((rows, By::Index(at), keys))
            })
            .min_by_key(|(rows, ..)| *rows)
            .filter(|(rows, ..)| *rows <= len / 2)
            .map(|(_, by, keys)| Self { by, keys })
    }

    /// Positions, in order, of every row that can match.
    pub(super) fn positions(&self, state: &CustomTableState) -> Vec<usize> {
        let mut found: Vec<usize> = Vec::new();

        for key in &self.keys {
            match self.by {
                By::Unique(at) => found.extend(state.rows.candidates(&state.unique, at, key)),
                By::Index(at) => found.extend(state.rows.indexed(&state.indexes, at, key)),
            }
        }

        found.sort_unstable();
        found.dedup();
        found
    }

    /// The columns used, for `EXPLAIN`.
    pub(super) fn describe(&self, state: &CustomTableState) -> String {
        match self.by {
            By::Unique(at) => {
                format!(
                    "unique key lookup ({})",
                    state.column_names(&state.unique[at])
                )
            }
            By::Index(at) => {
                let index = &state.indexes[at];
                format!(
                    "index lookup {} ({})",
                    index.name,
                    state.column_names(&index.columns)
                )
            }
        }
    }
}
