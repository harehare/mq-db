//! Expression rewriting: outer-reference substitution and constant folding.

use super::analysis::{Scopes, value_to_expr};
use super::compiled::eval_const;
use super::value::Row;
use sqlparser::ast::{Expr, InTarget, Query, VisitMut, VisitorMut};
use std::ops::ControlFlow;

/// Replaces `<alias>.<column>` with values from `outer_row` for aliases not
/// bound locally. Unqualified names are left alone.
/// Binds outer references in a correlated subquery to `outer_row`.
pub(super) fn substitute_outer_refs_query(query: &Query, outer_row: &Row) -> Query {
    struct Bind<'r> {
        outer_row: &'r Row,
        scopes: Scopes,
    }

    impl VisitorMut for Bind<'_> {
        type Break = ();

        fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
            self.scopes.enter(query);
            ControlFlow::Continue(())
        }

        fn post_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
            self.scopes.leave();
            ControlFlow::Continue(())
        }

        fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
            if self.scopes.outer_ref(expr).is_some() {
                let name = match expr {
                    Expr::Identifier(i) => i.value.clone(),
                    Expr::CompoundIdentifier(parts) => parts
                        .iter()
                        .map(|i| i.value.as_str())
                        .collect::<Vec<_>>()
                        .join("."),
                    _ => return ControlFlow::Continue(()),
                };
                if let Some(v) = self.outer_row.get(&name) {
                    *expr = value_to_expr(v);
                }
            }
            ControlFlow::Continue(())
        }
    }

    let mut bound = query.clone();
    let _ = VisitMut::visit(
        &mut bound,
        &mut Bind {
            outer_row,
            scopes: Scopes::default(),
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
