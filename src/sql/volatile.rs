//! Expressions that give another value each time they run.

use super::aggregate::{projection_col_name, resolve_order_expr_alias};
use super::analysis::validate_expr_columns;
use super::column::{Column, Columns};
use super::compiled::CompiledExpr;
use super::function::function_name;
use super::limits;
use super::value::Row;
use crate::MqdbError;
use sqlparser::ast::{
    Distinct, Expr, Ident, OrderBy, OrderByKind, Select, SelectItem, Visit, visit_expressions,
};
use std::ops::ControlFlow;
use std::sync::Arc;

const HIDDEN_PREFIX: &str = "__output";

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
    let target = resolve_order_expr_alias(key, projection);

    if target == *key || !calls_random(&target) {
        return None;
    }

    projection.iter().position(|item| {
        matches!(item, SelectItem::UnnamedExpr(e) | SelectItem::ExprWithAlias { expr: e, .. }
            if *e == target)
    })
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

pub(super) struct Bound {
    pub(super) select: Select,
    pub(super) order_by: Option<OrderBy>,
    pub(super) rows: Vec<Row>,
    pub(super) known_columns: Vec<Column>,
}

/// Evaluates each volatile item that is sorted by into a hidden column, which
/// both the sort and the output then read.
pub(super) fn bind_outputs(
    select: &Select,
    order_by: &Option<OrderBy>,
    mut rows: Vec<Row>,
    known_columns: &[Column],
) -> Result<Bound, MqdbError> {
    let mut select = select.clone();
    let mut order_by = order_by.clone();
    let projection = select.projection.clone();
    let mut items: Vec<usize> = Vec::new();
    let mut bind = |key: &mut Expr| {
        if let Some(item) = volatile_output(key, &projection) {
            let slot = items.iter().position(|&i| i == item).unwrap_or_else(|| {
                items.push(item);
                items.len() - 1
            });
            *key = hidden_ident(slot);
        }
    };

    if let Some(OrderByKind::Expressions(exprs)) = order_by.as_mut().map(|o| &mut o.kind) {
        exprs.iter_mut().for_each(|oe| bind(&mut oe.expr));
    }

    if let Some(Distinct::On(exprs)) = &mut select.distinct {
        exprs.iter_mut().for_each(&mut bind);
    }

    let mut exprs = Vec::with_capacity(items.len());

    for (slot, &i) in items.iter().enumerate() {
        let alias = match &select.projection[i] {
            SelectItem::ExprWithAlias { alias, .. } => alias.clone(),
            item => Ident::new(projection_col_name(item, i)),
        };
        let item = SelectItem::ExprWithAlias {
            expr: hidden_ident(slot),
            alias,
        };

        if let SelectItem::UnnamedExpr(e) | SelectItem::ExprWithAlias { expr: e, .. } =
            std::mem::replace(&mut select.projection[i], item)
        {
            exprs.push(e);
        }
    }

    let mut known_columns = known_columns.to_vec();
    let base = rows.first().map(|r| Arc::clone(&r.columns));
    let mut schema = base
        .as_ref()
        .map_or_else(|| known_columns.clone(), |c| c.to_vec());

    if !schema.is_empty() {
        validate_expr_columns(&exprs, &schema)?;
        schema.extend((0..exprs.len()).map(|i| Column::internal(&hidden_name(i))));
        known_columns = schema.clone();
    }

    if let Some(base) = base {
        let columns: Columns = schema.into();
        let compiled: Vec<CompiledExpr> =
            exprs.iter().map(|e| CompiledExpr::new(e, &base)).collect();

        for row in rows.iter_mut().take_while(|_| !limits::stop()) {
            let values: Vec<_> = compiled.iter().map(|c| c.eval(row)).collect();
            row.values.extend(values);
            row.columns = Arc::clone(&columns);
        }

        limits::check()?;
    }

    Ok(Bound {
        select,
        order_by,
        rows,
        known_columns,
    })
}

fn hidden_name(slot: usize) -> String {
    format!("{HIDDEN_PREFIX}{slot}")
}

fn hidden_ident(slot: usize) -> Expr {
    Expr::Identifier(Ident::new(hidden_name(slot)))
}
