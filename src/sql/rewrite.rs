//! Expression rewriting: outer-reference substitution and constant folding.

use super::analysis::{ColumnLookup, Scopes, value_to_expr};
use super::compiled::eval_const;
use super::value::Row;
use sqlparser::ast::{
    Expr, GroupByExpr, InTarget, OrderByKind, Query, SelectItem, SetExpr, TableFactor, VisitMut,
    VisitorMut,
};
use std::ops::ControlFlow;

/// Binds the outer references of a correlated subquery to `outer_row`.
pub(super) fn substitute_outer_refs_query(
    query: &Query,
    outer_row: &Row,
    lookup: &ColumnLookup<'_>,
) -> Query {
    struct Bind<'r> {
        outer_row: &'r Row,
        scopes: Scopes<'r>,
    }

    impl Bind<'_> {
        /// The value of `expr`, if it is an outer reference.
        fn outer_value(&self, expr: &Expr) -> Option<Expr> {
            self.scopes.outer_ref(expr)?;
            let name = match expr {
                Expr::Identifier(i) => i.value.clone(),
                Expr::CompoundIdentifier(parts) => parts
                    .iter()
                    .map(|i| i.value.as_str())
                    .collect::<Vec<_>>()
                    .join("."),
                _ => return None,
            };
            self.outer_row.get(&name).map(value_to_expr)
        }

        /// Substitutes a sort or group key, nested so that a number is not
        /// read as a position.
        fn bind_key(&self, key: &mut Expr) {
            if let Some(value) = self.outer_value(key) {
                *key = Expr::Nested(Box::new(value));
            }
        }

        fn bind_group_keys(&self, body: &mut SetExpr) {
            match body {
                SetExpr::Select(select) => {
                    // Keeps the column's name for a set operation's `ORDER BY`.
                    for item in &mut select.projection {
                        let SelectItem::UnnamedExpr(expr) = item else {
                            continue;
                        };
                        let name = match expr {
                            Expr::Identifier(i) => i.clone(),
                            Expr::CompoundIdentifier(parts) => match parts.last() {
                                Some(i) => i.clone(),
                                None => continue,
                            },
                            _ => continue,
                        };

                        if let Some(value) = self.outer_value(expr) {
                            *item = SelectItem::ExprWithAlias {
                                expr: value,
                                alias: name,
                            };
                        }
                    }

                    if let GroupByExpr::Expressions(keys, _) = &mut select.group_by {
                        keys.iter_mut().for_each(|k| self.bind_key(k));
                    }
                }
                SetExpr::SetOperation { left, right, .. } => {
                    self.bind_group_keys(left);
                    self.bind_group_keys(right);
                }
                _ => {}
            }
        }
    }

    impl VisitorMut for Bind<'_> {
        type Break = ();

        fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
            self.scopes.enter(query);
            self.bind_group_keys(&mut query.body);

            if let Some(order_by) = &mut query.order_by
                && let OrderByKind::Expressions(keys) = &mut order_by.kind
            {
                keys.iter_mut().for_each(|k| self.bind_key(&mut k.expr));
            }

            ControlFlow::Continue(())
        }

        fn post_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
            self.scopes.leave();
            ControlFlow::Continue(())
        }

        fn pre_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<()> {
            self.scopes.toggle_factor(factor);
            ControlFlow::Continue(())
        }

        fn post_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<()> {
            self.scopes.toggle_factor(factor);
            ControlFlow::Continue(())
        }

        fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
            if let Some(value) = self.outer_value(expr) {
                *expr = value;
            }
            ControlFlow::Continue(())
        }
    }

    let mut bound = query.clone();
    let _ = VisitMut::visit(
        &mut bound,
        &mut Bind {
            outer_row,
            scopes: Scopes::new(lookup),
        },
    );
    bound
}

fn is_constant_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Value(_) => true,
        Expr::UnaryOp { expr, .. }
        | Expr::IsNull(expr)
        | Expr::IsNotNull(expr)
        | Expr::Nested(expr)
        | Expr::Cast { expr, .. } => is_constant_expr(expr),
        Expr::BinaryOp { left, right, .. } => is_constant_expr(left) && is_constant_expr(right),
        Expr::Between {
            expr, low, high, ..
        } => is_constant_expr(expr) && is_constant_expr(low) && is_constant_expr(high),
        Expr::In {
            expr,
            target: InTarget::List(list),
            ..
        } => is_constant_expr(expr) && list.iter().all(is_constant_expr),
        _ => false,
    }
}

pub(super) fn fold_constants(expr: &Expr) -> Expr {
    let folded = match expr {
        Expr::BinaryOp { left, op, right } => Expr::BinaryOp {
            left: Box::new(fold_constants(left)),
            op: op.clone(),
            right: Box::new(fold_constants(right)),
        },
        Expr::UnaryOp { op, expr } => Expr::UnaryOp {
            op: *op,
            expr: Box::new(fold_constants(expr)),
        },
        Expr::Nested(inner) => Expr::Nested(Box::new(fold_constants(inner))),
        Expr::IsNull(inner) => Expr::IsNull(Box::new(fold_constants(inner))),
        Expr::IsNotNull(inner) => Expr::IsNotNull(Box::new(fold_constants(inner))),
        Expr::Between {
            expr,
            negated,
            low,
            high,
        } => Expr::Between {
            expr: Box::new(fold_constants(expr)),
            negated: *negated,
            low: Box::new(fold_constants(low)),
            high: Box::new(fold_constants(high)),
        },
        Expr::In {
            expr,
            target: InTarget::List(list),
            negated,
            global,
        } => Expr::In {
            expr: Box::new(fold_constants(expr)),
            target: InTarget::List(list.iter().map(fold_constants).collect()),
            negated: *negated,
            global: *global,
        },
        other => other.clone(),
    };
    if matches!(folded, Expr::Value(_)) || !is_constant_expr(&folded) {
        return folded;
    }

    value_to_expr(&eval_const(&folded))
}
