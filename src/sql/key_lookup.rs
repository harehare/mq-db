//! Finding the rows of a custom table by a `UNIQUE` key instead of a scan.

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

/// A `UNIQUE` key of which a `WHERE` allows only some values.
pub(super) struct KeyLookup {
    group: usize,
    keys: Vec<Vec<Value>>,
}

impl KeyLookup {
    /// The most selective lookup for `filter`; `None` if it fixes no whole key, or
    /// allows so many that a scan is as good.
    pub(super) fn plan(
        state: &CustomTableState,
        columns: &[Column],
        filter: Option<&Expr>,
    ) -> Option<Self> {
        if state.unique.is_empty() {
            return None;
        }

        let fixed: Vec<(usize, Vec<Value>)> = flatten_and_conjuncts(filter?)
            .into_iter()
            .filter_map(|c| fixed_column(c, columns))
            .collect();
        // Any conjunct will do for a column, as the rows found are checked again.
        let values = |column: &usize| fixed.iter().find(|(c, _)| c == column).map(|(_, v)| v);
        let (count, group) = state
            .unique
            .iter()
            .enumerate()
            .filter_map(|(at, group)| {
                let count = group
                    .iter()
                    .try_fold(1usize, |n, c| n.checked_mul(values(c)?.len()))?;
                Some((count, at))
            })
            .min()?;

        if count > 1 && count > state.rows.len() / 4 {
            return None;
        }

        let mut keys: Vec<Vec<Value>> = vec![Vec::new()];

        for allowed in state.unique[group].iter().filter_map(values) {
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

        Some(Self { group, keys })
    }

    /// Positions, in order, of every row that can match.
    pub(super) fn positions(&self, state: &CustomTableState) -> Vec<usize> {
        let mut found: Vec<usize> = self
            .keys
            .iter()
            .flat_map(|key| state.rows.candidates(&state.unique, self.group, key))
            .collect();
        found.sort_unstable();
        found.dedup();
        found
    }

    /// The key columns, for `EXPLAIN`.
    pub(super) fn describe(&self, state: &CustomTableState) -> String {
        let names: Vec<&str> = state.unique[self.group]
            .iter()
            .map(|&c| state.columns[c].as_str())
            .collect();
        format!("unique key lookup ({})", names.join(", "))
    }
}
