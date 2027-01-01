//! Expressions that give another value each time they run.

use super::aggregate::order_item;
use super::analysis::validate_expr_columns;
use super::column::Column;
use super::compiled::CompiledExpr;
use super::function::function_name;
use super::limits;
use super::value::{Row, Value};
use crate::MqdbError;
use sqlparser::ast::{
    Distinct, Expr, OrderBy, OrderByKind, Select, SelectItem, Visit, visit_expressions,
};
use std::ops::ControlFlow;

pub(super) fn calls_random(node: &impl Visit) -> bool {
    visit_expressions(node, |e| match e {
        Expr::Function(f) if function_name(f).eq_ignore_ascii_case("random") => {
            ControlFlow::Break(())
        }
        _ => ControlFlow::Continue(()),
    })
    .is_break()
}

/// The volatile SELECT item that `key` names by alias or position.
pub(super) fn volatile_output(key: &Expr, projection: &[SelectItem]) -> Option<usize> {
    order_item(key, projection).filter(|&i| calls_random(&projection[i]))
}

/// Whether `ORDER BY` or `DISTINCT ON` sorts by a volatile SELECT item.
pub(super) fn sorts_by_volatile_output(select: &Select, order_by: &Option<OrderBy>) -> bool {
    let order_keys = match order_by.as_ref().map(|o| &o.kind) {
        Some(OrderByKind::Expressions(exprs)) => exprs.as_slice(),
        _ => &[],
    };
    let distinct_keys = match &select.distinct {
        Some(Distinct::On(exprs)) => exprs.as_slice(),
        _ => &[],
    };

    order_keys
        .iter()
        .map(|oe| &oe.expr)
        .chain(distinct_keys)
        .any(|key| volatile_output(key, &select.projection).is_some())
}

/// The volatile SELECT items that are sorted by, each evaluated once per row
/// into a value past the row's columns, where no name can reach it.
#[derive(Default)]
pub(super) struct OutputValues {
    items: Vec<usize>,
    width: usize,
}

impl OutputValues {
    pub(super) fn bind(
        select: &Select,
        order_by: &Option<OrderBy>,
        rows: &mut [Row],
        known_columns: &[Column],
    ) -> Result<Self, MqdbError> {
        let order_keys = match order_by.as_ref().map(|o| &o.kind) {
            Some(OrderByKind::Expressions(exprs)) => exprs.as_slice(),
            _ => &[],
        };
        let distinct_keys = match &select.distinct {
            Some(Distinct::On(exprs)) => exprs.as_slice(),
            _ => &[],
        };
        let mut items = Vec::new();
        let mut exprs = Vec::new();

        for key in order_keys.iter().map(|oe| &oe.expr).chain(distinct_keys) {
            if let Some(i) = volatile_output(key, &select.projection)
                && !items.contains(&i)
                && let SelectItem::UnnamedExpr(e) | SelectItem::ExprWithAlias { expr: e, .. } =
                    &select.projection[i]
            {
                items.push(i);
                exprs.push(e);
            }
        }

        let columns = rows.first().map(|r| r.columns.clone());
        let schema = columns.as_deref().unwrap_or(known_columns);

        if !schema.is_empty() {
            for &e in &exprs {
                validate_expr_columns(e, schema)?;
            }
        }

        let Some(columns) = columns.filter(|_| !items.is_empty()) else {
            return Ok(Self { items, width: 0 });
        };
        let compiled: Vec<CompiledExpr> = exprs
            .into_iter()
            .map(|e| CompiledExpr::new(e, &columns))
            .collect();
        let width = columns.len();

        for row in rows.iter_mut().take_while(|_| !limits::stop()) {
            let values: Vec<_> = compiled.iter().map(|c| c.eval(row)).collect();
            limits::hold_built(&values);
            row.values.resize(width, Value::Null);
            row.values.extend(values);
        }

        limits::check()?;

        Ok(Self { items, width })
    }

    /// Where a row holds the value of SELECT item `item`, if it was bound.
    pub(super) fn position(&self, item: usize) -> Option<usize> {
        let slot = self.items.iter().position(|&i| i == item)?;

        Some(self.width + slot)
    }
}
