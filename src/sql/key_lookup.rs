//! Finding the rows of a custom table by a `UNIQUE` key or an index instead of a scan.

use super::column::Column;
use super::compiled::{column_index, eval_const};
use super::plan::flatten_and_conjuncts;
use super::rows::typed_value;
use super::value::Value;
use crate::storage::ordered_index::Bound;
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

/// The bounds that `conjunct` puts on a column.
fn column_bounds(conjunct: &Expr, columns: &[Column]) -> Vec<(usize, Bound)> {
    use std::cmp::Ordering::{Equal, Greater, Less};

    let bound = |column: &Expr, value: &Expr, allowed| {
        let column = column_index(column, columns)?;
        let value = is_literal(value).then(|| eval_const(value))?;
        matches!(value, Value::Int(_) | Value::Float(_) | Value::Str(_))
            .then_some((column, Bound { value, allowed }))
    };

    match conjunct {
        Expr::BinaryOp { left, op, right } => {
            // As written, and with the sides swapped.
            let (ahead, behind): (&[_], &[_]) = match op {
                BinaryOperator::Lt => (&[Less], &[Greater]),
                BinaryOperator::LtEq => (&[Less, Equal], &[Greater, Equal]),
                BinaryOperator::Gt => (&[Greater], &[Less]),
                BinaryOperator::GtEq => (&[Greater, Equal], &[Less, Equal]),
                _ => return Vec::new(),
            };

            bound(left, right, ahead)
                .or_else(|| bound(right, left, behind))
                .into_iter()
                .collect()
        }
        Expr::Between {
            expr,
            negated: false,
            low,
            high,
        } => [
            bound(expr, low, &[Greater, Equal]),
            bound(expr, high, &[Less, Equal]),
        ]
        .into_iter()
        .flatten()
        .collect(),
        _ => Vec::new(),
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

enum By {
    /// Position in [`CustomTableState::unique`].
    Unique(usize),
    /// Position in [`CustomTableState::indexes`].
    Index(usize),
    /// A range of this column, with the rows already found.
    Range(usize, Vec<usize>),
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

        let conjuncts = flatten_and_conjuncts(filter?);
        let fixed: Vec<(usize, Vec<Value>)> = conjuncts
            .iter()
            .filter_map(|c| fixed_column(c, columns))
            .collect();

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

        let exact = state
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
            .map(|(_, by, keys)| Self { by, keys });

        exact.or_else(|| Self::range(state, columns, &conjuncts))
    }

    /// Rows within the bounds on the first column of a key or an index.
    fn range(state: &CustomTableState, columns: &[Column], conjuncts: &[&Expr]) -> Option<Self> {
        let mut bounds: Vec<(usize, Vec<Bound>)> = Vec::new();

        for (column, bound) in conjuncts.iter().flat_map(|c| column_bounds(c, columns)) {
            match bounds.iter_mut().find(|(c, _)| *c == column) {
                Some((_, of_column)) => of_column.push(bound),
                None => bounds.push((column, vec![bound])),
            }
        }

        let leading = |column: &usize| {
            state.unique.iter().any(|g| g.first() == Some(column))
                || state
                    .indexes
                    .iter()
                    .any(|i| i.columns.first() == Some(column))
        };

        bounds
            .into_iter()
            .filter(|(column, _)| leading(column))
            .find_map(|(column, bounds)| {
                let ty = state.types.get(column).copied().unwrap_or_default();
                let found = state
                    .rows
                    .in_range(column, &bounds, state.rows.len() / 2, |row| {
                        row.get(column)
                            .map_or(Value::Null, |cell| typed_value(cell, ty))
                    })?;

                Some(Self {
                    by: By::Range(column, found),
                    keys: Vec::new(),
                })
            })
    }

    /// Positions, in order, of every row that can match.
    pub(super) fn positions(&self, state: &CustomTableState) -> Vec<usize> {
        let mut found: Vec<usize> = Vec::new();

        match &self.by {
            By::Unique(at) => {
                for key in &self.keys {
                    found.extend(state.rows.candidates(&state.unique, *at, key));
                }
            }
            By::Index(at) => {
                for key in &self.keys {
                    found.extend(state.rows.indexed(&state.indexes, *at, key));
                }
            }
            By::Range(_, rows) => found.extend(rows),
        }

        found.sort_unstable();
        found.dedup();
        found
    }

    /// The columns used, for `EXPLAIN`.
    pub(super) fn describe(&self, state: &CustomTableState) -> String {
        match self.by {
            By::Range(column, _) => format!("index range scan ({})", state.columns[column]),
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
